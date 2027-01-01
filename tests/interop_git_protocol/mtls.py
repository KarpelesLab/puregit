"""Compare smart discovery against a loopback server requiring mutual TLS."""
import base64
import hashlib
import os
import ssl
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


def openssl(*args, data=None):
    return subprocess.run(
        ("openssl", *args), input=data, check=True, stdout=subprocess.PIPE
    ).stdout


def certificates():
    key = ("-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes")
    openssl("req", "-x509", *key, "-days", "1", "-subj", "/CN=Local CA",
            "-addext", "basicConstraints=critical,CA:TRUE",
            "-keyout", "ca.key", "-out", "ca.pem")
    for name, purpose in [("client", "clientAuth"), ("server", "serverAuth")]:
        openssl("req", "-new", *key, "-subj", f"/CN={name}",
                "-keyout", f"{name}.key", "-out", f"{name}.csr")
        Path("extensions").write_text(
            "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature\n"
            f"extendedKeyUsage={purpose}\nsubjectAltName=IP:127.0.0.1\n"
        )
        openssl("x509", "-req", "-in", f"{name}.csr", "-days", "1",
                "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial",
                "-extfile", "extensions", "-out", f"{name}.pem")
    openssl("x509", "-in", "client.pem", "-outform", "DER", "-out", "client.der")
    openssl("pkcs8", "-topk8", "-nocrypt", "-in", "client.key",
            "-outform", "DER", "-out", "key.der")
    spki = openssl("pkey", "-in", "server.key", "-pubout", "-outform", "DER")
    return "sha256//" + base64.b64encode(hashlib.sha256(spki).digest()).decode()


def packet(line):
    return f"{len(line) + 4:04x}".encode() + line


class Handler(BaseHTTPRequestHandler):
    def handle(self):
        try:
            super().handle()
        except (BrokenPipeError, ConnectionResetError):
            # A client rejecting the server pin closes before sending HTTP.
            pass

    def do_GET(self):
        if self.path != "/repo/info/refs?service=git-upload-pack":
            self.send_error(404)
            return
        data = (packet(b"# service=git-upload-pack\n") + b"0000" +
                packet(b"1" * 40 + b" refs/heads/main\0ofs-delta\n") + b"0000")
        self.send_response(200)
        self.send_header("Content-Type", "application/x-git-upload-pack-advertisement")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def compare(puregit):
    pin = certificates()
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain("server.pem", "server.key")
    context.load_verify_locations("ca.pem")
    context.verify_mode = ssl.CERT_REQUIRED
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    with HTTPServer(("127.0.0.1", 0), Handler) as server:
        server.socket = context.wrap_socket(server.socket, server_side=True)
        url = "https://127.0.0.1:%d/repo" % server.server_port
        threading.Thread(target=server.serve_forever, daemon=True).start()

        def discover(tool, fingerprint=pin, identity=True, der=False):
            args = [tool, "-c", "http.sslCAInfo=ca.pem", "-c", "http.sslVersion=tlsv1.3",
                    "-c", "http.pinnedPubkey=" + fingerprint]
            if der:
                args += ["-c", "http.sslCertType=DER", "-c", "http.sslCert=client.der",
                         "-c", "http.sslKeyType=DER", "-c", "http.sslKey=key.der"]
            elif identity:
                args += ["-c", "http.sslCert=client.pem", "-c", "http.sslKey=client.key"]
            return subprocess.run([*args, "ls-remote", url], timeout=20, capture_output=True)

        for tool in ["git", puregit]:
            result = discover(tool)
            assert result.returncode == 0, (tool, result.stderr)
            assert result.stdout == b"1" * 40 + b"\trefs/heads/main\n", result.stdout
            assert discover(tool, identity=False).returncode != 0
            assert discover(tool, "sha256//" + "A" * 43 + "=").returncode != 0
        result = discover(puregit, der=True)
        assert result.returncode == 0, result.stderr
        server.shutdown()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        os.chdir(directory)
        os.environ.update(HOME=directory, GIT_CONFIG_NOSYSTEM="1", NO_PROXY="*", no_proxy="*")
        compare(sys.argv[1])
