//! Demangle имён: Rust (legacy и v0, без хеша), MSVC C++ (`?…`),
//! Itanium C++ (`_Z…`). Уже читаемые имена (процедуры PDB, DWARF) — как
//! есть.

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
}
