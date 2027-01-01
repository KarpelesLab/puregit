//! Low-speed response checks for both buffered requests and pack readers.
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
        let mut start = Instant::now();
        let mut response = request.send_streaming(
            |_| (),
            |chunk| {
                meter.account(chunk.len(), start.elapsed())?;
                // Retain rsurl::Request::send's 256 MiB buffered response limit.
                if data.len().saturating_add(chunk.len()) > 256 << 20 {
                    return Err(io::Error::other("HTTP response too large").into());
                }
                data.extend_from_slice(chunk);
                start = Instant::now();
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
