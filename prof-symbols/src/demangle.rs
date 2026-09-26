//! Demangle имён: Rust (legacy и v0, без хеша), MSVC C++ (`?…`),
//! Itanium C++ (`_Z…`). Уже читаемые имена (процедуры PDB, DWARF) — как
//! есть, кроме Rust-имён в MSVC-виде: rustc под `*-windows-msvc` пишет в
//! PDB имена вида `app::impl$3::run`, `closure$0`, `ref$<slice2$<u8> >` —
//! они переводятся в Rust-вид (`app::{impl#3}::run`, `{closure#0}`,
//! `&[u8]`), как `rustfilt` и v0-demangling.

use std::borrow::Cow;

/// Читаемое имя символа. Неизвестная схема или ошибка разбора — имя как
/// есть.
#[must_use]
pub fn demangle(name: &str) -> Cow<'_, str> {
    // Rust: legacy `_ZN…E` (Itanium-подобная) и v0 `_R…` — rustc-demangle
    // распознаёт обе; `{:#}` — без хеша `::h0123…`.
    if let Ok(d) = rustc_demangle::try_demangle(name) {
        return Cow::Owned(format!("{d:#}"));
    }
    if name.starts_with('?') {
        let flags = msvc_demangler::DemangleFlags::NAME_ONLY;
        if let Ok(d) = msvc_demangler::demangle(name, flags) {
            return Cow::Owned(d);
        }
        return Cow::Borrowed(name);
    }
    if let Some(itanium) = itanium_body(name)
        && let Ok(sym) = cpp_demangle::Symbol::new(itanium)
    {
        let opts = cpp_demangle::DemangleOptions::new()
            .no_params()
            .no_return_type();
        if let Ok(d) = sym.demangle_with_options(&opts) {
            return Cow::Owned(d);
        }
    }
    // MSVC-вид (`$`-имена rustc) и обобщённые имена PDB (`Vec<u8,Global> >`
    // → `Vec<u8, Global>`); не разобралось — как есть.
    if name.contains('$') || name.contains('<') {
        let d = msvc_rust(name);
        if d != name {
            return Cow::Owned(d);
        }
    }
    Cow::Borrowed(name)
}

/// Тело имени Itanium: `_Z…` или `__Z…` (Mach-O добавляет `_`).
fn itanium_body(name: &str) -> Option<&str> {
    if name.starts_with("_Z") {
        Some(name)
    } else if name.starts_with("__Z") {
        Some(&name[1..])
    } else {
        None
    }
}

/// Rust-имя в MSVC-виде (`rustc` для CodeView) → Rust-вид. Не разобралось
/// целиком — хотя бы сегменты `impl$N` / `closure$N`.
fn msvc_rust(name: &str) -> String {
    let mut p = Parser {
        s: name.as_bytes(),
        at: 0,
    };
    match p.path() {
        Some(out) if p.at == p.s.len() => out,
        _ => name
            .split("::")
            .map(|seg| disambiguated(seg).unwrap_or_else(|| seg.to_owned()))
            .collect::<Vec<_>>()
            .join("::"),
    }
}

/// `impl$3` → `{impl#3}`, `closure$0` → `{closure#0}`, `async_fn$1` →
/// `{async_fn#1}`.
fn disambiguated(seg: &str) -> Option<String> {
    let (word, n) = seg.split_once('$')?;
    let ok = !word.is_empty()
        && word.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !n.is_empty()
        && n.bytes().all(|b| b.is_ascii_digit());
    ok.then(|| format!("{{{word}#{n}}}"))
}

struct Parser<'a> {
    s: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn skip_ws(&mut self) {
        while self.s.get(self.at) == Some(&b' ') {
            self.at += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        self.skip_ws();
        if self.s.get(self.at) == Some(&c) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    /// Имя сегмента: всё до `<`, `>`, `,`, `::`, пробела.
    fn ident(&mut self) -> Option<&str> {
        self.skip_ws();
        let start = self.at;
        while let Some(&c) = self.s.get(self.at) {
            if matches!(c, b'<' | b'>' | b',' | b' ')
                || (c == b':' && self.s.get(self.at + 1) == Some(&b':'))
            {
                break;
            }
            self.at += 1;
        }
        (self.at > start)
            .then(|| std::str::from_utf8(&self.s[start..self.at]).ok())
            .flatten()
    }

    /// Аргументы `<a,b>` (после `<`).
    fn args(&mut self) -> Option<Vec<String>> {
        let mut out = Vec::new();
        if self.eat(b'>') {
            return Some(out);
        }
        loop {
            out.push(self.path()?);
            if self.eat(b',') {
                continue;
            }
            if self.eat(b'>') {
                return Some(out);
            }
            return None;
        }
    }

    /// Путь `a::b<c>::d` (тип или функция).
    fn path(&mut self) -> Option<String> {
        let mut out = String::new();
        loop {
            let ident = self.ident()?.to_owned();
            let args = if self.eat(b'<') {
                Some(self.args()?)
            } else {
                None
            };
            if !out.is_empty() {
                out.push_str("::");
            }
            out.push_str(&segment(&ident, args)?);
            self.skip_ws();
            if self.s[self.at..].starts_with(b"::") {
                self.at += 2;
            } else {
                return Some(out);
            }
        }
    }
}

/// Один сегмент: особые типы MSVC-вида rustc (`ref$<T>`, `tuple$<…>`, …),
/// номера (`closure$0`), обычное имя с аргументами.
fn segment(ident: &str, args: Option<Vec<String>>) -> Option<String> {
    let one = |args: &Option<Vec<String>>| match args.as_deref() {
        Some([a]) => Some(a.clone()),
        _ => None,
    };
    Some(match ident {
        "ref$" => format!("&{}", one(&args)?),
        "ref_mut$" => format!("&mut {}", one(&args)?),
        "ptr_const$" => format!("*const {}", one(&args)?),
        "ptr_mut$" => format!("*mut {}", one(&args)?),
        "slice$" | "slice2$" => format!("[{}]", one(&args)?),
        "str$" => "str".to_owned(),
        "never$" => "!".to_owned(),
        "array$" => match args.as_deref() {
            Some([t, n]) => format!("[{t}; {n}]"),
            _ => return None,
        },
        "tuple$" => match args.as_deref() {
            Some([]) | None => "()".to_owned(),
            Some([a]) => format!("({a},)"),
            Some(list) => format!("({})", list.join(", ")),
        },
        // Перечисления: `enum2$<T>` — сам тип (варианты — дальше по пути).
        "enum$" | "enum2$" => args.as_deref()?.first()?.clone(),
        "dyn$" => format!("dyn {}", args.as_deref()?.join(" + ")),
        "assoc$" => match args.as_deref() {
            Some([name, ty]) => format!("{name} = {ty}"),
            _ => return None,
        },
        _ => {
            let base = disambiguated(ident).unwrap_or_else(|| ident.to_owned());
            match args {
                Some(a) => format!("{base}<{}>", a.join(", ")),
                None => base,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::demangle;

    #[test]
    fn schemes() {
        assert_eq!(
            demangle("_ZN4core3fmt5write17h0123456789abcdefE"),
            "core::fmt::write"
        );
        assert_eq!(
            demangle("_RNvCs1234_7mycrate3foo"),
            "mycrate::foo",
            "v0 без хеша крейта"
        );
        assert_eq!(demangle("?func@ns@@YAHH@Z"), "ns::func");
        assert_eq!(demangle("_ZN2ns4funcEi"), "ns::func");
        assert_eq!(demangle("__ZN2ns4funcEi"), "ns::func");
        assert_eq!(demangle("CreateFileW"), "CreateFileW");
        assert_eq!(demangle("app::main"), "app::main");
        assert_eq!(demangle("?broken"), "?broken");
    }

    #[test]
    fn rust_names_in_msvc_form() {
        for (msvc, rust) in [
            (
                "prof_symbols::backend::impl$3::lookup",
                "prof_symbols::backend::{impl#3}::lookup",
            ),
            ("app::main::closure$0", "app::main::{closure#0}"),
            ("app::run::async_fn$0", "app::run::{async_fn#0}"),
            (
                "core::ptr::drop_in_place<alloc::vec::Vec<u8,alloc::alloc::Global> >::closure$1",
                "core::ptr::drop_in_place<alloc::vec::Vec<u8, alloc::alloc::Global>>::{closure#1}",
            ),
            (
                "core::slice::impl$0::iter<ref$<str$> >",
                "core::slice::{impl#0}::iter<&str>",
            ),
            (
                "alloc::raw_vec::RawVec<tuple$<u32,ref_mut$<slice2$<u8> > >,alloc::alloc::Global>::grow_one",
                "alloc::raw_vec::RawVec<(u32, &mut [u8]), alloc::alloc::Global>::grow_one",
            ),
            ("app::f<tuple$<> >", "app::f<()>"),
            (
                "app::f<array$<u8,16>,ptr_const$<u8> >",
                "app::f<[u8; 16], *const u8>",
            ),
            (
                "core::ptr::drop_in_place<enum2$<core::option::Option<app::Big> > >",
                "core::ptr::drop_in_place<core::option::Option<app::Big>>",
            ),
            (
                "alloc::boxed::Box<dyn$<core::ops::function::Fn<tuple$<>,assoc$<Output,u8> > > >::new",
                "alloc::boxed::Box<dyn core::ops::function::Fn<(), Output = u8>>::new",
            ),
        ] {
            assert_eq!(demangle(msvc), rust, "{msvc}");
        }
        // Не разобралось целиком — хотя бы номера сегментов.
        assert_eq!(demangle("app::impl$2::f<oops"), "app::{impl#2}::f<oops");
        // `$` не из rustc — как есть (кроме номеров).
        assert_eq!(demangle("__imp_$weird"), "__imp_$weird");
        // Обобщённые имена без `$` (C++ и Rust из PDB) — пробелы `> >`, `,`.
        assert_eq!(
            demangle("std::vector<int,std::allocator<int> >::push_back"),
            "std::vector<int, std::allocator<int>>::push_back"
        );
        for same in [
            "std::operator<<<char>",
            "ns::<lambda_1>::operator()",
            "`anonymous namespace'::f<int>",
        ] {
            assert_eq!(demangle(same), same);
        }
    }
}
