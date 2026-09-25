//! `prof check`: бюджеты и правила гигиены для CI.
//!
//! Код выхода: 0 — нет `Error`, 1 — есть `Error`, 2 — не прочитан захват,
//! база или бюджеты. Форматы: текст, Markdown, JSON (`Report` через serde),
//! JUnit XML (одна проверка на правило; `Error` — провал).

use std::fmt::Write as _;
use std::path::Path;

use prof_core::Capture;
use prof_core::analysis::fmt_ns;
use prof_core::insights::{self, Budgets, Evidence, Insight, Report, Severity};
use serde_json::json;

use crate::table::at;
use crate::{Fail, Format, Output, load};

/// Ссылка для людей.
fn evidence_text(c: &Capture, e: &Evidence) -> String {
    let start = c.start_ns();
    match e {
        Evidence::Range { start_ns, end_ns } => {
            format!("range {} .. {}", at(*start_ns, start), at(*end_ns, start))
        }
        Evidence::Callsite { name, .. } => format!("callsite {name}"),
        Evidence::Thread { id, name } => format!("thread {name} ({id})"),
        Evidence::Frame {
            number,
            start_ns,
            end_ns,
            ..
        } => format!(
            "frame #{number} at {} ({})",
            at(*start_ns, start),
            fmt_ns(end_ns.saturating_sub(*start_ns) as f64)
        ),
        Evidence::Zone {
            thread_id,
            depth,
            start_ns,
        } => format!(
            "zone on thread {thread_id}, depth {depth}, at {}",
            at(*start_ns, start)
        ),
        Evidence::Callstack { id, text } => format!("stack #{id}: {text}"),
    }
}

fn summary(report: &Report) -> String {
    format!(
        "{} error(s), {} warning(s), {} info",
        report.count(Severity::Error),
        report.count(Severity::Warn),
        report.count(Severity::Info)
    )
}

fn text(file: &Path, c: &Capture, report: &Report, sources: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "prof check {}{sources}: {}",
        file.display(),
        summary(report)
    );
    if report.incomplete {
        out.push_str("note: the capture has data loss; insights are computed on incomplete data\n");
    }
    for i in &report.insights {
        let _ = writeln!(
            out,
            "\n{:<5} {:<24} {}",
            i.severity.label().to_uppercase(),
            i.rule(),
            i.title
        );
        for line in i.detail.lines() {
            let _ = writeln!(out, "      {line}");
        }
        for e in i.evidence.iter().take(5) {
            let _ = writeln!(out, "      -> {}", evidence_text(c, e));
        }
        if i.evidence.len() > 5 {
            let _ = writeln!(out, "      -> … {} more", i.evidence.len() - 5);
        }
    }
    let _ = writeln!(
        out,
        "\nresult: {}",
        if report.has_errors() { "FAIL" } else { "ok" }
    );
    out
}

fn md_escape(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', "<br>")
}

fn markdown(file: &Path, c: &Capture, report: &Report, sources: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "### prof check `{}` — {}\n",
        file.display(),
        if report.has_errors() { "FAIL" } else { "ok" }
    );
    let _ = writeln!(out, "{}{sources}\n", summary(report));
    if report.incomplete {
        out.push_str(
            "> **Note:** the capture has data loss; insights are computed on incomplete data.\n\n",
        );
    }
    if report.insights.is_empty() {
        return out;
    }
    out.push_str("| severity | rule | finding | where |\n|---|---|---|---|\n");
    for i in &report.insights {
        let wh: Vec<String> = i
            .evidence
            .iter()
            .take(3)
            .map(|e| evidence_text(c, e))
            .collect();
        let _ = writeln!(
            out,
            "| {} | `{}` | {} | {} |",
            i.severity.label(),
            i.rule(),
            md_escape(&i.title),
            md_escape(&wh.join("; "))
        );
    }
    out
}

fn xml_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            c if (c as u32) < 0x20 && c != '\n' && c != '\t' => {}
            c => o.push(c),
        }
    }
    o
}

/// JUnit: проверка = правило; `Error` — `<failure>`, `Warn`/`Info` —
/// `<system-out>` (видно в CI, но не валит сборку).
fn junit(file: &Path, report: &Report) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let failures = report
        .rules
        .iter()
        .filter(|r| {
            report
                .insights
                .iter()
                .any(|i| i.severity == Severity::Error && rule_of(i) == **r)
        })
        .count();
    let _ = writeln!(
        out,
        "<testsuite name=\"prof check {}\" tests=\"{}\" failures=\"{failures}\">",
        xml_escape(&file.display().to_string()),
        report.rules.len()
    );
    for rule in &report.rules {
        let mine: Vec<&Insight> = report
            .insights
            .iter()
            .filter(|i| rule_of(i) == *rule)
            .collect();
        let _ = write!(out, "  <testcase classname=\"prof\" name=\"{rule}\"");
        if mine.is_empty() {
            out.push_str("/>\n");
            continue;
        }
        out.push_str(">\n");
        for i in mine.iter().filter(|i| i.severity == Severity::Error) {
            let _ = writeln!(
                out,
                "    <failure message=\"{}\">{}</failure>",
                xml_escape(&i.title),
                xml_escape(&i.detail)
            );
        }
        let notes: Vec<String> = mine
            .iter()
            .filter(|i| i.severity != Severity::Error)
            .map(|i| format!("[{}] {}", i.severity.label(), i.title))
            .collect();
        if !notes.is_empty() {
            let _ = writeln!(
                out,
                "    <system-out>{}</system-out>",
                xml_escape(&notes.join("\n"))
            );
        }
        out.push_str("  </testcase>\n");
    }
    out.push_str("</testsuite>\n");
    out
}

/// Правило, которое выдало вывод (улучшения выдаёт правило регрессий,
/// резервные виды — правило `reserved`).
fn rule_of(i: &Insight) -> &'static str {
    use prof_core::insights::InsightKind as K;
    match i.kind {
        K::ZoneImprovement => K::ZoneRegression.id(),
        k if k.is_reserved() => "reserved",
        k => k.id(),
    }
}

pub(crate) fn check(
    file: &Path,
    budgets: Option<&Path>,
    baseline: Option<&Path>,
    format: Format,
) -> Result<Output, Fail> {
    let (capture, _) = load::capture(file)?;
    let budgets_file = budgets;
    let budgets = match budgets {
        Some(p) => load::budgets(p)?,
        None => Budgets::default(),
    };
    let base = match baseline {
        Some(p) => Some(load::capture(p)?.0),
        None => None,
    };
    let report = insights::run(&capture, &budgets, base.as_ref());
    let mut sources = String::new();
    if let Some(b) = budgets_file {
        let _ = write!(sources, " with budgets {}", b.display());
    }
    if let Some(b) = baseline {
        let _ = write!(sources, " vs baseline {}", b.display());
    }
    let text = match format {
        Format::Text => text(file, &capture, &report, &sources),
        Format::Md => markdown(file, &capture, &report, &sources),
        Format::Junit => junit(file, &report),
        Format::Json => {
            let v = json!({
                "file": file.display().to_string(),
                "baseline": baseline.map(|b| b.display().to_string()),
                "ok": !report.has_errors(),
                "errors": report.count(Severity::Error),
                "warnings": report.count(Severity::Warn),
                "infos": report.count(Severity::Info),
                "report": report,
            });
            let mut s = serde_json::to_string_pretty(&v).unwrap_or_default();
            s.push('\n');
            s
        }
    };
    Ok(Output {
        text,
        code: u8::try_from(report.exit_code()).unwrap_or(1),
    })
}
