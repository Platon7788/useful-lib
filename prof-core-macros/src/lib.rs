//! Атрибут `#[profile]` для `prof-core` (реэкспорт `prof_core::profile`).
//!
//! ```ignore
//! #[prof_core::profile]                                  // имя = путь функции
//! fn parse() {}
//!
//! #[prof_core::profile(name = "render", category = "gpu", color = 0x40A0FF)]
//! fn draw() {}
//!
//! #[prof_core::profile]                                  // зона на каждый poll
//! async fn load() {}
//!
//! #[prof_core::profile(callstack)]                       // со стеком вызовов
//! fn upload() {}
//!
//! #[prof_core::profile(name = "decode", callstack = 24)] // своей глубины
//! fn decode() {}
//! ```
//!
//! `callstack` — зоны колсайта пишутся со стеком вызовов (фича
//! `callstack` prof-core; глубина — профайлера или заданная), первый кадр
//! — сама функция.
//!
//! Синхронная функция получает `let _zone = profile_scope!(…)` первой
//! строкой тела. Асинхронная — обёртку future, открывающую зону на каждом
//! `poll` (гард не живёт через `.await`, future остаётся `Send`).

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{Expr, ItemFn, LitStr, Token, parse_macro_input};

struct Args {
    name: Option<LitStr>,
    category: Option<LitStr>,
    color: Option<Expr>,
    /// `callstack` (`Some(None)`) или `callstack = N` (`Some(Some(N))`).
    callstack: Option<Option<Expr>>,
}

impl Parse for Args {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut args = Self {
            name: None,
            category: None,
            color: None,
            callstack: None,
        };
        let metas = Punctuated::<syn::Meta, Token![,]>::parse_terminated(input)?;
        for meta in metas {
            let pair = match meta {
                syn::Meta::NameValue(pair) => pair,
                syn::Meta::Path(path) if path.is_ident("callstack") => {
                    args.callstack = Some(None);
                    continue;
                }
                other => {
                    return Err(syn::Error::new_spanned(
                        other,
                        "ожидается `ключ = значение` или `callstack`",
                    ));
                }
            };
            let key = pair
                .path
                .get_ident()
                .map(ToString::to_string)
                .unwrap_or_default();
            let lit = |e: &Expr| match e {
                Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(s),
                    ..
                }) => Ok(s.clone()),
                other => Err(syn::Error::new_spanned(
                    other,
                    "ожидается строковый литерал",
                )),
            };
            match key.as_str() {
                "name" => args.name = Some(lit(&pair.value)?),
                "category" => args.category = Some(lit(&pair.value)?),
                "color" => args.color = Some(pair.value.clone()),
                "callstack" => args.callstack = Some(Some(pair.value.clone())),
                _ => {
                    return Err(syn::Error::new_spanned(
                        pair.path,
                        "известные ключи: name, category, color, callstack",
                    ));
                }
            }
        }
        Ok(args)
    }
}

/// Зона на всё тело функции. См. документацию крейта.
#[proc_macro_attribute]
pub fn profile(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(attr as Args);
    let mut func = parse_macro_input!(item as ItemFn);
    let location = location(&args);
    let block = &func.block;
    let stack = args.callstack.as_ref().map(|depth| match depth {
        None => quote!(::prof_core::CallsiteStack::Default),
        Some(d) => quote!(::prof_core::CallsiteStack::depth((#d) as u32)),
    });
    let body: TokenStream2 = if func.sig.asyncness.is_some() {
        let stack = stack.unwrap_or_else(|| quote!(::prof_core::CallsiteStack::Off));
        quote! {{
            static __PROF_SLOT: ::prof_core::LocationSlot = ::prof_core::LocationSlot::new();
            ::prof_core::__private::instrument_stack(
                &__PROF_SLOT,
                || #location,
                #stack,
                async move #block,
            ).await
        }}
    } else {
        let open = match stack {
            Some(stack) => {
                quote!(::prof_core::__private::scope_stack(&__PROF_SLOT, || #location, #stack))
            }
            None => quote!(::prof_core::__private::scope(&__PROF_SLOT, || #location)),
        };
        quote! {{
            static __PROF_SLOT: ::prof_core::LocationSlot = ::prof_core::LocationSlot::new();
            let _prof_zone = if ::prof_core::is_armed() {
                #open
            } else {
                ::prof_core::Guard::disabled()
            };
            #block
        }}
    };
    *func.block = syn::parse2(body).unwrap_or_else(|err| syn::Block {
        brace_token: Default::default(),
        stmts: vec![syn::Stmt::Expr(
            syn::Expr::Verbatim(err.to_compile_error()),
            None,
        )],
    });
    quote!(#func).into()
}

fn location(args: &Args) -> TokenStream2 {
    let name = match &args.name {
        Some(name) => quote!(#name),
        None => quote!(::prof_core::function_name!()),
    };
    let category = args.category.as_ref().map(|c| quote!(.with_category(#c)));
    let color = args.color.as_ref().map(|c| quote!(.with_color(#c)));
    quote! {{
        let __prof_fn = ::prof_core::function_name!();
        let __prof_name = #name;
        ::prof_core::Location::new(__prof_name, ::core::file!(), ::core::line!(), __prof_fn)
            #category #color
    }}
}
