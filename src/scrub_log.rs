//! A `tracing_subscriber` writer that runs every formatted event line through
//! the secret value scrubber ([`noetl_executor::secret_scrubber`]).
//!
//! Every `tracing_subscriber::fmt()` subscriber the CLI installs wraps its
//! writer in [`ScrubbingMakeWriter`], so a registered secret that reaches a
//! log field (an error quoting a credential, a source poll failure) never
//! reaches the terminal.  When nothing is registered the bytes pass straight
//! through (one atomic load per write).

use std::io::{self, Write};

use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::util::SubscriberInitExt;

/// Wraps a [`MakeWriter`]; see the module docs.
#[derive(Debug, Clone)]
pub struct ScrubbingMakeWriter<M> {
    inner: M,
}

impl<M> ScrubbingMakeWriter<M> {
    pub fn new(inner: M) -> Self {
        Self { inner }
    }
}

/// The writer [`ScrubbingMakeWriter`] hands out.
pub struct ScrubbingWriter<W> {
    inner: W,
}

impl<W: Write> Write for ScrubbingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !noetl_executor::secret_scrubber::is_scrubbing() {
            return self.inner.write(buf);
        }
        // The fmt layer formats a whole event and writes it in one call, so
        // `buf` is one complete line: scrub it as text.
        let text = String::from_utf8_lossy(buf);
        let scrubbed = noetl_executor::secret_scrubber::scrub_str(&text);
        self.inner.write_all(scrubbed.as_bytes())?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<'a, M: MakeWriter<'a>> MakeWriter<'a> for ScrubbingMakeWriter<M> {
    type Writer = ScrubbingWriter<M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        ScrubbingWriter {
            inner: self.inner.make_writer(),
        }
    }
}

/// The subscriber the long-running commands install: `RUST_LOG` filtering
/// (default `info`) and `make_writer` wrapped in [`ScrubbingMakeWriter`];
/// `ansi` turns colour codes on or off.
pub fn subscriber<M>(make_writer: M, ansi: bool) -> impl tracing::Subscriber + Send + Sync + 'static
where
    M: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(ScrubbingMakeWriter::new(make_writer))
        .with_ansi(ansi)
        .finish()
}

/// Install [`subscriber`] on stderr as the process-wide default (colours only
/// when stderr is a terminal).  A no-op if the process already installed one.
pub fn init_stderr() {
    use std::io::IsTerminal;
    let _ = subscriber(std::io::stderr, std::io::stderr().is_terminal()).try_init();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_logged_secret_is_scrubbed() {
        const TOKEN: &str = "tracing-secret-5e6f7a";
        let _l = noetl_executor::secret_scrubber::test_lock();
        let capture = Capture::default();
        let sink = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(ScrubbingMakeWriter::new(move || sink.clone()))
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!("before any scope {}", "plain-text");
            let _g = noetl_executor::secret_scrubber::begin_run();
            noetl_executor::secret_scrubber::register(TOKEN);
            tracing::warn!(error = %format!("upstream said {TOKEN}"), "call failed with {TOKEN}");
        });
        let out = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(out.contains("plain-text"), "{out}");
        assert!(out.contains("call failed with [REDACTED]"), "{out}");
        assert!(out.contains("upstream said [REDACTED]"), "{out}");
        assert!(!out.contains(TOKEN), "{out}");
    }

    /// The subscriber `noetl serve` / `noetl subscribe` install scrubs too.
    #[test]
    fn the_installed_subscriber_scrubs() {
        const TOKEN: &str = "installed-subscriber-secret-81c2";
        let _l = noetl_executor::secret_scrubber::test_lock();
        let capture = Capture::default();
        let sink = capture.clone();
        tracing::subscriber::with_default(subscriber(move || sink.clone(), false), || {
            let _g = noetl_executor::secret_scrubber::begin_run();
            noetl_executor::secret_scrubber::register(TOKEN);
            tracing::warn!(error = %format!("upstream said {TOKEN}"), "task failed: {TOKEN}");
        });
        let out = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(out.contains("task failed: [REDACTED]"), "{out}");
        assert!(!out.contains(TOKEN), "{out}");
    }
}
