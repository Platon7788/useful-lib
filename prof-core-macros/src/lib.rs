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
//!
//! #[prof_core::profile(category = "db", arg = format_args!("{:#x}", entry))]
//! fn query(entry: u64) {}                                // текст зоны
//! ```
//!
//! Ключи — в любом порядке, каждый не больше раза: `name`, `category`,
//! `color`, `callstack` / `callstack = N`, `arg = выражение` (текст зоны,
//! `Display`; параметры функции уже видны; вычисляется только при
//! включённой записи — как аргумент `profile_scope!`). `arg` — только у
//! синхронной функции: у асинхронной зона открывается на каждый `poll`.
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
    /// `arg = выражение`: текст зоны (`Display`).
    arg: Option<Expr>,
}

impl Parse for Args {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut args = Self {
            name: None,
            category: None,
            color: None,
            callstack: None,
            arg: None,
        };
        let metas = Punctuated::<syn::Meta, Token![,]>::parse_terminated(input)?;
        for meta in metas {
            let pair = match meta {
                syn::Meta::NameValue(pair) => pair,
                syn::Meta::Path(path) if path.is_ident("callstack") => {
                    if args.callstack.is_some() {
                        return Err(syn::Error::new_spanned(path, "`callstack` задан дважды"));
                    }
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
            let twice = || {
                Err(syn::Error::new_spanned(
                    &pair.path,
                    format!("`{key}` задан дважды"),
                ))
            };
            match key.as_str() {
                "name" if args.name.is_some() => return twice(),
                "name" => args.name = Some(lit(&pair.value)?),
                "category" if args.category.is_some() => return twice(),
                "category" => args.category = Some(lit(&pair.value)?),
                "color" if args.color.is_some() => return twice(),
                "color" => args.color = Some(pair.value.clone()),
                "callstack" if args.callstack.is_some() => return twice(),
                "callstack" => args.callstack = Some(Some(pair.value.clone())),
                "arg" if args.arg.is_some() => return twice(),
                "arg" => args.arg = Some(pair.value.clone()),
                _ => {
                    return Err(syn::Error::new_spanned(
                        pair.path,
                        "известные ключи: name, category, color, callstack, arg",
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
    let core = match proc_macro_crate::crate_name("prof-core") {
        Ok(proc_macro_crate::FoundCrate::Name(name)) => {
            let ident = proc_macro2::Ident::new(&name, proc_macro2::Span::call_site());
            quote!(::#ident)
        }
        // В integration-тестах package тот же, но crate другой;
        // self-alias prof_core работает и внутри самой библиотеки.
        Ok(proc_macro_crate::FoundCrate::Itself) => quote!(::prof_core),
        Err(error) => {
            return syn::Error::new(proc_macro2::Span::call_site(), error.to_string())
                .to_compile_error()
                .into();
        }
    };
    let location = location(&args, &core);
    let block = &func.block;
    let stack = args.callstack.as_ref().map(|depth| match depth {
        None => quote!(#core::CallsiteStack::Default),
        Some(d) => quote!(#core::CallsiteStack::depth((#d) as u32)),
    });
    let body: TokenStream2 = if func.sig.asyncness.is_some() {
        if let Some(arg) = &args.arg {
            return syn::Error::new_spanned(
                arg,
                "`arg` — только у синхронной функции (у async зона открывается на каждый poll)",
            )
            .to_compile_error()
            .into();
        }
        let stack = stack.unwrap_or_else(|| quote!(#core::CallsiteStack::Off));
        quote! {{
            static __PROF_SLOT: #core::LocationSlot = #core::LocationSlot::new();
            #core::__private::instrument_stack(
                &__PROF_SLOT,
                || #location,
                #stack,
                async move #block,
            ).await
        }}
    } else {
        let open = match (stack, &args.arg) {
            (Some(stack), None) => {
                quote!(#core::__private::scope_stack(&__PROF_SLOT, || #location, #stack))
            }
            (None, None) => quote!(#core::__private::scope(&__PROF_SLOT, || #location)),
            (Some(stack), Some(arg)) => quote!(#core::__private::scope_stack_arg(
                &__PROF_SLOT,
                || #location,
                #stack,
                &#arg,
            )),
            (None, Some(arg)) => {
                quote!(#core::__private::scope_arg(&__PROF_SLOT, || #location, &#arg))
            }
        };
        quote! {{
            static __PROF_SLOT: #core::LocationSlot = #core::LocationSlot::new();
            let _prof_zone = if #core::is_armed() {
                #open
            } else {
                #core::Guard::disabled()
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

fn location(args: &Args, core: &TokenStream2) -> TokenStream2 {
    let name = match &args.name {
        Some(name) => quote!(#name),
        None => quote!(#core::function_name!()),
    };
    let category = args.category.as_ref().map(|c| quote!(.with_category(#c)));
    let color = args.color.as_ref().map(|c| quote!(.with_color(#c)));
    quote! {{
        let __prof_fn = #core::function_name!();
        let __prof_name = #name;
        #core::Location::new(__prof_name, ::core::file!(), ::core::line!(), __prof_fn)
            #category #color
    }}
}
