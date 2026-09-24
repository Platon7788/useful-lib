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
//! ```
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
}

impl Parse for Args {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut args = Self {
            name: None,
            category: None,
            color: None,
        };
        let pairs = Punctuated::<syn::MetaNameValue, Token![,]>::parse_terminated(input)?;
        for pair in pairs {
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
                _ => {
                    return Err(syn::Error::new_spanned(
                        pair.path,
                        "известные ключи: name, category, color",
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
    let body: TokenStream2 = if func.sig.asyncness.is_some() {
        quote! {{
            static __PROF_SLOT: ::prof_core::LocationSlot = ::prof_core::LocationSlot::new();
            ::prof_core::__private::instrument(
                &__PROF_SLOT,
                || #location,
                async move #block,
            ).await
        }}
    } else {
        quote! {{
            static __PROF_SLOT: ::prof_core::LocationSlot = ::prof_core::LocationSlot::new();
            let _prof_zone = if ::prof_core::is_armed() {
                ::prof_core::__private::scope(&__PROF_SLOT, || #location)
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
