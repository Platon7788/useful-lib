//! Адаптер `tracing` (фича `tracing`): спаны → зоны, поля → аргумент
//! зоны, события → сообщения.
//!
//! ```
//! use prof_core::{Profiler, tracing::ProfLayer};
//! use tracing_subscriber::layer::SubscriberExt;
//!
//! let profiler = Profiler::manual();
//! profiler.set_enabled(true);
//! let subscriber = tracing_subscriber::registry().with(ProfLayer::new(profiler.clone()));
//! tracing::subscriber::with_default(subscriber, || {
//!     let span = tracing::info_span!("load", file = "a.bin");
//!     let _enter = span.enter();
//!     tracing::warn!(bytes = 12, "short read");
//! });
//! assert!(!profiler.sync().is_empty());
//! ```
//!
//! # Async
//!
//! Спан входит и выходит на **каждом** `poll` (`Instrument`), поэтому
//! зона = один опрос future на одном потоке — это и есть честная картина
//! работы асинхронной задачи. Гард `profile_scope!` через `.await`
//! держать нельзя; используйте `tracing::Instrument`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::sync::Mutex;

use tracing_core::callsite::Identifier;
use tracing_core::field::{Field, Visit};
use tracing_core::span::{Attributes, Id, Record};
use tracing_core::{Event, Level as TraceLevel, Metadata, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

use crate::format::Level;
use crate::location::{Location, LocationId, intern};
use crate::profiler::{Profiler, ZoneToken};

/// Слой `tracing_subscriber`, пишущий в [`Profiler`].
#[derive(Debug)]
pub struct ProfLayer {
    profiler: Profiler,
    callsites: Mutex<HashMap<Identifier, LocationId>>,
}

/// Данные спана в расширениях реестра.
struct SpanData {
    location: LocationId,
    fields: String,
}

thread_local! {
    /// Открытые на этом потоке входы в спаны: `(id спана, токен зоны)`.
    static ENTERED: RefCell<Vec<(u64, ZoneToken)>> = const { RefCell::new(Vec::new()) };
}

impl ProfLayer {
    /// Слой поверх `profiler`.
    #[must_use]
    pub fn new(profiler: Profiler) -> Self {
        Self {
            profiler,
            callsites: Mutex::new(HashMap::new()),
        }
    }

    fn location(&self, meta: &'static Metadata<'static>) -> LocationId {
        let mut map = self
            .callsites
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *map.entry(meta.callsite()).or_insert_with(|| {
            let mut loc = Location::new(
                meta.name(),
                meta.file().unwrap_or(""),
                meta.line().unwrap_or(0),
                meta.module_path().unwrap_or(meta.target()),
            );
            loc.category = std::borrow::Cow::Borrowed(meta.target());
            intern(loc)
        })
    }
}

/// Поля в строку `name=value name2=value2`.
struct Fields<'a>(&'a mut String);

impl Visit for Fields<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.sep();
        if field.name() == "message" {
            self.0.push_str(value);
        } else {
            let _ = write!(self.0, "{}={value}", field.name());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.sep();
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else {
            let _ = write!(self.0, "{}={value:?}", field.name());
        }
    }
}

impl Fields<'_> {
    fn sep(&mut self) {
        if !self.0.is_empty() {
            self.0.push(' ');
        }
    }
}

const fn level(l: &TraceLevel) -> Level {
    match *l {
        TraceLevel::TRACE => Level::Trace,
        TraceLevel::DEBUG => Level::Debug,
        TraceLevel::INFO => Level::Info,
        TraceLevel::WARN => Level::Warn,
        TraceLevel::ERROR => Level::Error,
    }
}

impl<S> Layer<S> for ProfLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut fields = String::new();
        attrs.record(&mut Fields(&mut fields));
        span.extensions_mut().insert(SpanData {
            location: self.location(attrs.metadata()),
            fields,
        });
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        if let Some(data) = span.extensions_mut().get_mut::<SpanData>() {
            values.record(&mut Fields(&mut data.fields));
        }
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        if !self.profiler.is_enabled() {
            return;
        }
        let Some(span) = ctx.span(id) else { return };
        let ext = span.extensions();
        let Some(data) = ext.get::<SpanData>() else {
            return;
        };
        let arg: Option<&dyn fmt::Display> = if data.fields.is_empty() {
            None
        } else {
            Some(&data.fields)
        };
        if let Some(token) = self.profiler.begin_detached(data.location, arg) {
            let _ = ENTERED.try_with(|e| e.borrow_mut().push((id.into_u64(), token)));
        }
    }

    fn on_exit(&self, id: &Id, _ctx: Context<'_, S>) {
        let raw = id.into_u64();
        let token = ENTERED
            .try_with(|e| {
                let mut e = e.borrow_mut();
                let pos = e.iter().rposition(|(sid, _)| *sid == raw)?;
                Some(e.remove(pos).1)
            })
            .ok()
            .flatten();
        if let Some(token) = token {
            self.profiler.end_detached(token);
        }
    }

    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        if !self.profiler.is_enabled() {
            return;
        }
        let meta = event.metadata();
        let mut text = String::new();
        event.record(&mut Fields(&mut text));
        let id = self.location(meta);
        self.profiler.message(id, level(meta.level()), text);
    }
}
