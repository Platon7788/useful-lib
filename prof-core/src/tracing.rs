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
use std::sync::atomic::{AtomicU64, Ordering};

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
    id: u64,
    profiler: Profiler,
    callsites: Mutex<HashMap<Identifier, LocationId>>,
}

/// Данные спана в расширениях реестра.
#[derive(Default)]
struct SpanLayers(HashMap<u64, SpanData>);

struct SpanData {
    location: LocationId,
    fields: FieldValues,
}

thread_local! {
    /// Открытые на этом потоке входы в спаны: `(id слоя, id спана, токен или sentinel)`.
    static ENTERED: RefCell<Vec<(u64, u64, Option<ZoneToken>)>> = const { RefCell::new(Vec::new()) };
}

static NEXT_LAYER: AtomicU64 = AtomicU64::new(1);

impl ProfLayer {
    /// Слой поверх `profiler`.
    #[must_use]
    pub fn new(profiler: Profiler) -> Self {
        Self {
            id: NEXT_LAYER.fetch_add(1, Ordering::Relaxed),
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

/// Актуальные значения, максимум 32 поля по 1984 байта. Обновление
/// заменяет прежнее значение, в том числе пока запись выключена.
#[derive(Default)]
struct FieldValues(Vec<(usize, &'static str, String)>, bool);

/// Ограниченный форматтер: даже Debug, игнорирующий Err, не раздувает String.
struct BoundedText {
    text: String,
    limit: usize,
    truncated: bool,
}

impl BoundedText {
    fn new(limit: usize) -> Self {
        Self {
            text: String::new(),
            limit,
            truncated: false,
        }
    }

    fn finish(mut self) -> String {
        if self.truncated && self.limit >= 3 {
            let mut end = self.text.len().min(self.limit - 3);
            while !self.text.is_char_boundary(end) {
                end -= 1;
            }
            self.text.truncate(end);
            self.text.push('…');
        }
        self.text
    }
}

impl fmt::Write for BoundedText {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        let left = self.limit.saturating_sub(self.text.len());
        let mut end = value.len().min(left);
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        self.text.push_str(&value[..end]);
        if end < value.len() {
            self.truncated = true;
            return Err(fmt::Error);
        }
        Ok(())
    }
}

impl FieldValues {
    fn set(&mut self, field: &Field, value: String) {
        if let Some(old) = self.0.iter_mut().find(|v| v.0 == field.index()) {
            old.2 = value;
        } else if self.0.len() < 32 {
            self.0.push((field.index(), field.name(), value));
            self.0.sort_unstable_by_key(|v| v.0);
        } else {
            self.1 = true;
        }
    }

    fn update(&mut self, updates: Self) {
        self.1 |= updates.1;
        for value in updates.0 {
            if let Some(old) = self.0.iter_mut().find(|v| v.0 == value.0) {
                *old = value;
            } else if self.0.len() < 32 {
                self.0.push(value);
            } else {
                self.1 = true;
            }
        }
        self.0.sort_unstable_by_key(|v| v.0);
    }

    fn render(&self, limit: usize) -> String {
        let mut out = BoundedText::new(limit);
        for (i, (_, name, value)) in self.0.iter().enumerate() {
            if i > 0 && out.write_str(" ").is_err() {
                break;
            }
            if *name != "message" && write!(out, "{name}=").is_err() {
                break;
            }
            if out.write_str(value).is_err() {
                break;
            }
        }
        if self.1 {
            let _ = out.write_str(" …[поля ограничены]");
        }
        out.finish()
    }
}

impl Visit for FieldValues {
    fn record_str(&mut self, field: &Field, value: &str) {
        let mut out = BoundedText::new(crate::format::MAX_MESSAGE_BYTES);
        let _ = out.write_str(value);
        self.set(field, out.finish());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let mut out = BoundedText::new(crate::format::MAX_MESSAGE_BYTES);
        let _ = write!(out, "{value:?}");
        self.set(field, out.finish());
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
        let mut fields = FieldValues::default();
        attrs.record(&mut fields);
        let data = SpanData {
            location: self.location(attrs.metadata()),
            fields,
        };
        let mut ext = span.extensions_mut();
        if ext.get_mut::<SpanLayers>().is_none() {
            ext.insert(SpanLayers::default());
        }
        if let Some(layers) = ext.get_mut::<SpanLayers>() {
            layers.0.insert(self.id, data);
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut updates = FieldValues::default();
        // Пользовательский Debug выполняется без замка extensions.
        values.record(&mut updates);
        if let Some(data) = span
            .extensions_mut()
            .get_mut::<SpanLayers>()
            .and_then(|layers| layers.0.get_mut(&self.id))
        {
            data.fields.update(updates);
        }
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        let token = if self.profiler.is_enabled() {
            ctx.span(id).and_then(|span| {
                let ext = span.extensions();
                let data = ext.get::<SpanLayers>()?.0.get(&self.id)?;
                let text = data.fields.render(crate::format::MAX_ARG_BYTES);
                let arg = (!text.is_empty()).then_some(&text as &dyn fmt::Display);
                self.profiler.begin_detached(data.location, arg)
            })
        } else {
            None
        };
        // Даже выключенный рекурсивный вход получает свой sentinel:
        // его выход не должен закрыть активный внешний вход.
        let _ = ENTERED.try_with(|e| e.borrow_mut().push((self.id, id.into_u64(), token)));
    }

    fn on_exit(&self, id: &Id, _ctx: Context<'_, S>) {
        let raw = id.into_u64();
        let token = ENTERED
            .try_with(|e| {
                let mut e = e.borrow_mut();
                let pos = e
                    .iter()
                    .rposition(|(layer, sid, _)| *layer == self.id && *sid == raw)?;
                e.remove(pos).2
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
        let mut fields = FieldValues::default();
        event.record(&mut fields);
        let text = fields.render(crate::format::MAX_MESSAGE_BYTES);
        let id = self.location(meta);
        self.profiler.message(id, level(meta.level()), text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_formatter_keeps_unicode_boundaries_even_if_writer_ignores_errors() {
        let mut text = BoundedText::new(9);
        for _ in 0..10_000 {
            let _ = text.write_str("界");
        }
        let result = text.finish();
        assert_eq!(result, "界界…");
        assert!(result.len() <= 9);
    }
}
