//! Low-speed checks for request bodies, buffered responses and pack readers.
use super::config::Settings;
use std::io::{self, Read};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(super) struct Limit {
    pub bytes_per_second: u64,
    pub window: Duration,
}

struct Meter {
    limit: Limit,
    elapsed: Duration,
    bytes: u128,
}

impl Meter {
    fn new(limit: Limit) -> Self {
        Self {
            limit,
            elapsed: Duration::ZERO,
            bytes: 0,
        }
    }

    fn account(&mut self, n: usize, elapsed: Duration) -> io::Result<()> {
        self.elapsed += elapsed;
        self.bytes += n as u128;
        if self.elapsed >= self.limit.window {
            let rate = self.bytes * 1_000_000_000 / self.elapsed.as_nanos();
            if rate < u128::from(self.limit.bytes_per_second) {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "HTTP transfer below {} bytes/sec for {} seconds",
                        self.limit.bytes_per_second,
                        self.limit.window.as_secs()
                    ),
                ));
            }
            self.elapsed = Duration::ZERO;
            self.bytes = 0;
        }
        Ok(())
    }
}

// rsurl reports a cumulative count after each successful write. A replay
// (authentication or redirect) starts again at zero. Begin timing at the
// first callback, excluding connection setup and TLS negotiation.
struct Upload {
    meter: Meter,
    last: Option<(u64, Instant)>,
}

impl Upload {
    fn advance(&mut self, sent: u64, now: Instant) -> io::Result<()> {
        if let Some((previous, start)) = self.last.replace((sent, now)) {
            if sent <= previous {
                self.meter = Meter::new(self.meter.limit);
            } else {
                self.meter
                    .account((sent - previous) as usize, now.duration_since(start))?;
            }
        }
        Ok(())
    }
}

struct Monitored<R> {
    inner: R,
    meter: Option<Meter>,
}

impl<R: Read> Read for Monitored<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(meter) = &mut self.meter else {
            return self.inner.read(buf);
        };
        // Exclude time spent by the caller indexing or hashing a pack.
        let start = Instant::now();
        let count = self.inner.read(buf)?;
        meter.account(count, start.elapsed())?;
        Ok(count)
    }
}

impl Settings {
    pub(crate) fn with_upload<T>(
        &self,
        request: rsurl::Request,
        send: impl FnOnce(rsurl::Request) -> rsurl::Result<T>,
    ) -> rsurl::Result<T> {
        let Some(limit) = self.low_speed else {
            return send(request);
        };
        let upload = std::sync::Mutex::new(Upload {
            meter: Meter::new(limit),
            last: None,
        });
        let token = rsurl::CancelToken::new();
        let stop = token.clone();
        let request = request
            .cancel_token(token.clone())
            .on_upload_progress(move |sent, _| {
                let mut progress = upload.lock().unwrap_or_else(|e| e.into_inner());
                if progress.advance(sent, Instant::now()).is_err() {
                    stop.cancel();
                }
            });
        let result = send(request);
        if token.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "HTTP upload below {} bytes/sec for {} seconds",
                    limit.bytes_per_second,
                    limit.window.as_secs()
                ),
            )
            .into());
        }
        result
    }

    pub(crate) fn monitor<R: Read>(&self, reader: R) -> impl Read + use<R> {
        Monitored {
            inner: reader,
            meter: self.low_speed.map(Meter::new),
        }
    }

    pub(crate) fn send(&self, request: rsurl::Request) -> rsurl::Result<rsurl::Response> {
        let Some(limit) = self.low_speed else {
            return request.send();
        };
        let mut meter = Meter::new(limit);
        let mut data = Vec::new();
        // A long, healthy upload must not count against the response.
        let start = std::cell::Cell::new(Instant::now());
        let mut response = request.send_streaming(
            |_| start.set(Instant::now()),
            |chunk| {
                meter.account(chunk.len(), start.get().elapsed())?;
                // Retain rsurl::Request::send's 256 MiB buffered response limit.
                if data.len().saturating_add(chunk.len()) > 256 << 20 {
                    return Err(io::Error::other("HTTP response too large").into());
                }
                data.extend_from_slice(chunk);
                start.set(Instant::now());
                Ok(())
            },
        )?;
        response.body = data;
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_replays_start_with_a_fresh_window() {
        let second = Duration::from_secs(1);
        let mut upload = Upload {
            meter: Meter::new(Limit {
                bytes_per_second: 100,
                window: second * 2,
            }),
            last: None,
        };
        let t = Instant::now();
        upload.advance(100, t).unwrap();
        upload.advance(5000, t + second).unwrap();
        upload.advance(100, t + second * 10).unwrap();
        upload.advance(200, t + second * 11).unwrap();
        assert_eq!(
            upload.advance(299, t + second * 12).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn slow_request_body_cancels_an_actual_transfer() {
        struct Slow;
        impl Read for Slow {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                std::thread::sleep(Duration::from_millis(30));
                buf[0] = b'x';
                Ok(1)
            }
        }
        // The listener's backlog is sufficient for four bytes. A timeout
        // waiting for a response is distinct from upload cancellation.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/upload", listener.local_addr().unwrap());
        let req = rsurl::Request::new("PUT", &url)
            .unwrap()
            .read_timeout(Some(Duration::from_secs(2)))
            .body_reader(Slow, 4);
        let mut settings = Settings::default();
        settings.low_speed = Some(Limit {
            bytes_per_second: 1000,
            window: Duration::from_millis(20),
        });
        let error = settings.with_upload(req, rsurl::Request::send).unwrap_err();
        assert!(
            error.is_timeout() && error.to_string().contains("HTTP upload below"),
            "{error}"
        );
    }

    #[test]
    fn a_fast_interval_cannot_mask_a_later_slow_one() {
        let second = Duration::from_secs(1);
        let mut meter = Meter::new(Limit {
            bytes_per_second: 500,
            window: second * 2,
        });
        meter.account(4000, second).unwrap();
        meter.account(1, second).unwrap();
        meter.account(999, second).unwrap();
        meter.account(1, second).unwrap();
        meter.account(999, second).unwrap();
        assert_eq!(
            meter.account(0, second).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}
