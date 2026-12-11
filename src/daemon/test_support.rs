//! Shared fixtures for the daemon submodule unit tests.

use std::collections::HashMap;

/// Build a per-species threshold map from `(sci_name, threshold)` pairs.
pub(super) fn thresholds(pairs: &[(&str, f64)]) -> HashMap<String, f64> {
    pairs.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect()
}

/// Minimal global test subscriber that keeps every call site's cached
/// [`tracing::subscriber::Interest`] at `sometimes()` while emitting nothing
/// itself.
///
/// Without this, `tracing-core`'s `Dispatchers::has_just_one` fast path lets a
/// parallel test thread with no subscriber evaluate an unregistered call site
/// against `NoSubscriber`, caching `Interest::never()` globally even while
/// another thread is inside `tracing::subscriber::with_default`. Keeping a
/// `sometimes()` global default forces every call site to consult the calling
/// thread's active subscriber deterministically.
struct AlwaysSometimes;

impl tracing::Subscriber for AlwaysSometimes {
    fn register_callsite(
        &self,
        _metadata: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }

    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        Some(tracing::level_filters::LevelFilter::TRACE)
    }

    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        false
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, _event: &tracing::Event<'_>) {}

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// What `f` logged on this thread at `level` and above, as text.
pub(super) fn logged<R>(level: tracing::Level, f: impl FnOnce() -> R) -> (R, String) {
    static GLOBAL_INIT: std::sync::Once = std::sync::Once::new();
    #[derive(Clone, Default)]
    struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    GLOBAL_INIT.call_once(|| {
        let _ = tracing::subscriber::set_global_default(AlwaysSometimes);
    });
    let buf = Buf::default();
    let writer = buf.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(level)
        .finish();
    let out = tracing::subscriber::with_default(subscriber, f);
    let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    (out, text)
}
