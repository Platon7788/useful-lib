//! Экспорт в Chrome Trace Event JSON (фича `chrome`).

use std::io::{self, Write};

use crate::capture::Capture;
use crate::location::LocationId;

fn json_str(out: &mut Vec<u8>, s: &str) {
    out.push(b'"');
    for c in s.chars() {
        match c {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    out.push(b'"');
}

fn micros(out: &mut Vec<u8>, ns: u64) {
    let _ = write!(out, "{}.{:03}", ns / 1000, ns % 1000);
}

/// Экспорт в Chrome Trace Event JSON: зоны — `X` (текст, число и цвет — в
/// `args`), сообщения — `i` на своём потоке, отметки кадров — глобальные
/// `i`, разрывные кадры и аннотации — асинхронные `b`/`e`, ряды — `C`,
/// имена потоков — `M`. Открытые зоны тянутся до конца истории.
///
/// # Errors
///
/// Ошибка записи `w`.
pub fn write_chrome_trace(capture: &Capture, w: &mut impl Write) -> io::Result<()> {
    let pid = capture.info().map_or(1, |i| i.pid.max(1));
    let now = capture.last_event_ns();
    let mut out: Vec<u8> = Vec::with_capacity(1 << 16);
    out.extend_from_slice(b"{\"displayTimeUnit\":\"ns\",\"traceEvents\":[\n");
    let mut first = true;
    let mut sep = |out: &mut Vec<u8>| {
        if !first {
            out.extend_from_slice(b",\n");
        }
        first = false;
    };
    let name_of = |id: LocationId| capture.location(id).map_or("?", |l| l.name.as_ref());
    for lane in capture.lanes() {
        sep(&mut out);
        let _ = write!(
            out,
            "{{\"ph\":\"M\",\"name\":\"thread_name\",\"pid\":{pid},\"tid\":{},\"args\":{{\"name\":",
            lane.thread_id()
        );
        json_str(&mut out, lane.name());
        out.extend_from_slice(b"}}");
        for depth in 0..lane.depth_count() {
            for zone in lane.zones(depth) {
                sep(&mut out);
                out.extend_from_slice(b"{\"ph\":\"X\",\"name\":");
                json_str(&mut out, name_of(zone.location));
                if let Some(loc) = capture.location(zone.location)
                    && !loc.category.is_empty()
                {
                    out.extend_from_slice(b",\"cat\":");
                    json_str(&mut out, &loc.category);
                }
                let _ = write!(out, ",\"pid\":{pid},\"tid\":{},\"ts\":", lane.thread_id());
                micros(&mut out, zone.start_ns);
                out.extend_from_slice(b",\"dur\":");
                micros(&mut out, zone.duration_or(now));
                let (arg, value, color) =
                    (lane.arg(zone), lane.zone_value(zone), lane.zone_color(zone));
                if arg.is_some() || value.is_some() || color.is_some() {
                    out.extend_from_slice(b",\"args\":{");
                    let mut comma = false;
                    if let Some(arg) = arg {
                        out.extend_from_slice(b"\"arg\":");
                        json_str(&mut out, arg);
                        comma = true;
                    }
                    if let Some(v) = value {
                        if comma {
                            out.push(b',');
                        }
                        if v.as_f64().is_finite() {
                            let _ = write!(out, "\"value\":{v}");
                        } else {
                            let _ = write!(out, "\"value\":\"{v}\"");
                        }
                        comma = true;
                    }
                    if let Some(c) = color {
                        if comma {
                            out.push(b',');
                        }
                        let _ = write!(out, "\"color\":\"#{c:06X}\"");
                    }
                    out.push(b'}');
                }
                out.push(b'}');
            }
            if out.len() > 1 << 20 {
                w.write_all(&out)?;
                out.clear();
            }
        }
        for m in lane.messages() {
            sep(&mut out);
            out.extend_from_slice(b"{\"ph\":\"i\",\"s\":\"t\",\"name\":");
            json_str(&mut out, lane.message_text(m));
            let _ = write!(
                out,
                ",\"cat\":\"{}\",\"pid\":{pid},\"tid\":{},\"ts\":",
                m.level.label(),
                lane.thread_id()
            );
            micros(&mut out, m.time_ns);
            out.push(b'}');
        }
    }
    let mut async_id = 0u64;
    let mut async_pair = |out: &mut Vec<u8>,
                          sep: &mut dyn FnMut(&mut Vec<u8>),
                          cat: &str,
                          name: &str,
                          a: u64,
                          b: u64| {
        async_id += 1;
        for (ph, t) in [("b", a), ("e", b)] {
            sep(out);
            let _ = write!(out, "{{\"ph\":\"{ph}\",\"cat\":\"{cat}\",\"name\":");
            json_str(out, name);
            let _ = write!(out, ",\"id\":{async_id},\"pid\":{pid},\"tid\":0,\"ts\":");
            micros(out, t);
            out.push(b'}');
        }
    };
    for frames in capture.frame_sets() {
        let name = name_of(frames.location());
        if frames.is_discontinuous() {
            for &(start, end) in frames.spans() {
                async_pair(&mut out, &mut sep, "frame", name, start, end);
            }
            continue;
        }
        for &t in frames.marks() {
            sep(&mut out);
            out.extend_from_slice(b"{\"ph\":\"i\",\"s\":\"g\",\"name\":");
            json_str(&mut out, name);
            let _ = write!(out, ",\"pid\":{pid},\"tid\":0,\"ts\":");
            micros(&mut out, t);
            out.push(b'}');
        }
    }
    for a in capture.annotations() {
        async_pair(
            &mut out,
            &mut sep,
            "annotation",
            &a.text,
            a.start_ns,
            a.end_ns,
        );
    }
    for series in capture.series() {
        let name = name_of(series.location());
        for &(t, v) in series.points() {
            if !v.is_finite() {
                continue;
            }
            sep(&mut out);
            out.extend_from_slice(b"{\"ph\":\"C\",\"name\":");
            json_str(&mut out, name);
            let _ = write!(out, ",\"pid\":{pid},\"ts\":");
            micros(&mut out, t);
            let _ = write!(out, ",\"args\":{{\"value\":{v}}}}}");
        }
    }
    out.extend_from_slice(b"\n]}\n");
    w.write_all(&out)
}
