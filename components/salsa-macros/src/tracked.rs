use proc_macro2::{Delimiter, Group, TokenStream, TokenTree};
use syn::Item;
use syn::parse::discouraged::Speculative;
use syn::parse::{ParseStream, Parser};
use syn::spanned::Spanned;

use crate::token_stream_with_error;

pub(crate) fn tracked(
    args: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    let item = match parse_tracked_item(input.clone().into()) {
        Some(item) => item,
        None => parse_macro_input!(input as Item),
    };
    let res = match item {
        syn::Item::Struct(item) => crate::tracked_struct::tracked_struct(args, item),
        syn::Item::Fn(item) => crate::tracked_fn::tracked_fn(args, item),
        syn::Item::Impl(item) => crate::tracked_impl::tracked_impl(args, item, &input),
        _ => Err(syn::Error::new(
            item.span(),
            "tracked can only be applied to structs, functions, and impls",
        )),
    };
    match res {
        Ok(s) => s.into(),
        Err(err) => token_stream_with_error(input, err),
    }
}

/// Let syn parse the header with an empty body. We can then decide which
/// bodies need expression parsing without walking the rest of the item.
fn parse_tracked_item(input: TokenStream) -> Option<Item> {
    let mut tokens: Vec<_> = input.into_iter().collect();
    let TokenTree::Group(body) = tokens.pop()? else {
        return None;
    };
    if body.delimiter() != Delimiter::Brace {
        return None;
    }

    let mut empty = Group::new(Delimiter::Brace, TokenStream::new());
    empty.set_span(body.span());
    tokens.push(TokenTree::Group(empty));
    let mut item = syn::parse2::<Item>(tokens.into_iter().collect()).ok()?;
    match &mut item {
        Item::Fn(function) if function.sig.receiver().is_none() => {
            *function.block = parse_fn_body(&mut function.attrs, body).ok()?;
        }
        Item::Impl(imp) if imp.trait_.is_none() => {
            parse_impl_body(imp, body)?;
        }
        // Other items, including structs, need their original bodies.
        _ => return None,
    }
    Some(item)
}

fn parse_fn_body(attrs: &mut Vec<syn::Attribute>, body: Group) -> syn::Result<syn::Block> {
    // Parse only the leading #![...] attributes for the wrapper and body filters.
    let mut stmts = body.stream();
    let mut tokens = stmts.clone().into_iter();
    let mut prefix = TokenStream::new();
    while let Some(TokenTree::Punct(hash)) = tokens.next()
        && hash.as_char() == '#'
        && let Some(TokenTree::Punct(bang)) = tokens.next()
        && bang.as_char() == '!'
    {
        prefix.extend([TokenTree::Punct(hash), TokenTree::Punct(bang)]);
        prefix.extend(tokens.next());
    }
    if !prefix.is_empty() {
        let inner = syn::Attribute::parse_inner.parse2(prefix)?;
        stmts = body_without_inner_attrs(&body, inner.len());
        attrs.extend(inner);
    }
    Ok(syn::Block {
        brace_token: syn::token::Brace(body.delim_span()),
        stmts: vec![syn::Stmt::Expr(syn::Expr::Verbatim(stmts), None)],
    })
}

// Rebuilding the stream from the remaining tokens can turn `2 * (1 + 2)`
// into `2 * 1 + 2` for a macro's `$e:expr` (rust-lang/rust#67062). Give
// macro_rules! the original body so rustc preserves the fragment's grouping.
fn body_without_inner_attrs(body: &Group, count: usize) -> TokenStream {
    let name = crate::hygiene::Hygiene::from2(body).ident("tracked_body");
    // Match one `#! $attrN:tt` per attribute. This leaves a leading `#[...]`
    // on the first statement alone and consumes long doc comments in one step.
    let ignored = (0..count).map(|i| quote::format_ident!("attr{i}"));
    quote! {
        macro_rules! #name {
            (#(#! $#ignored:tt)* $($body:tt)*) => {{ $($body)* }};
        }
        #name! #body
    }
}

fn parse_impl_body(item: &mut syn::ItemImpl, body: Group) -> Option<()> {
    let parse_body = |input: ParseStream<'_>| {
        item.attrs.extend(input.call(syn::Attribute::parse_inner)?);
        while !input.is_empty() {
            item.items.push(parse_impl_item(input)?);
        }
        Ok(())
    };
    // On failure, let the normal parser report errors against the original input.
    parse_body.parse2(body.stream()).ok()
}

fn parse_impl_item(input: ParseStream<'_>) -> syn::Result<syn::ImplItem> {
    // Probe on a fork so syn can still parse the whole item from its first attribute.
    let ahead = input.fork();
    let mut attrs = ahead.call(syn::Attribute::parse_outer)?;
    let vis = ahead.parse()?;
    let mut modifiers = syn::FnModifiers::default();
    modifiers.defaultness = ahead.parse()?;
    let Ok(sig) = ahead.parse::<syn::Signature>() else {
        return input.parse();
    };
    if !ahead.peek(syn::token::Brace) {
        return input.parse();
    }
    let body = ahead.parse::<Group>()?;

    if attrs.iter().any(crate::tracked_impl::is_tracked_attr) {
        let block = parse_fn_body(&mut attrs, body)?;
        input.advance_to(&ahead);
        return Ok(syn::ImplItem::Fn(syn::ImplItemFn {
            attrs,
            vis,
            modifiers,
            sig,
            block,
        }));
    }

    // Copy the original method, including the body as a single token tree.
    let mut method = TokenStream::new();
    while input.cursor() != ahead.cursor() {
        method.extend([input.parse::<TokenTree>()?]);
    }
    Ok(syn::ImplItem::Verbatim(method))
}

#[cfg(test)]
mod tests {
    use super::parse_tracked_item;
    use syn::Item;

    #[test]
    fn preserve_query_body_as_tokens() {
        let body = quote! {
            let x = input.value(db);
            x + 1
        };
        let Item::Fn(item) = parse_tracked_item(quote! {
            pub fn query(db: &dyn Db, input: Input) -> u32 { #body }
        })
        .unwrap() else {
            panic!("unexpected item")
        };
        let [syn::Stmt::Expr(syn::Expr::Verbatim(tokens), None)] = item.block.stmts.as_slice()
        else {
            panic!("expected a verbatim body");
        };
        assert_eq!(tokens.to_string(), body.to_string());
    }

    #[test]
    fn preserve_function_attributes() {
        let tokens = quote! {
            #[inline]
            pub fn query(db: &dyn Db) -> u32 {
                #![allow(unused_variables)]
                #![cfg_attr(all(), allow(unused_mut))]
                #[allow(unused)]
                let x = 1;
                2
            }
        };
        let Item::Fn(item) = parse_tracked_item(tokens.clone()).unwrap() else {
            panic!()
        };
        assert_eq!(item.attrs.len(), 3);
        assert!(matches!(
            item.block.stmts.as_slice(),
            [syn::Stmt::Expr(syn::Expr::Verbatim(_), None)]
        ));
        let parsed = syn::parse2::<syn::ItemFn>(tokens).unwrap();
        assert_eq!(item.attrs, parsed.attrs);
    }

    #[test]
    fn fall_back_for_receivers_structs_and_invalid_attributes() {
        assert!(parse_tracked_item(quote! { fn query(self, db: &dyn Db) {} }).is_none());
        assert!(parse_tracked_item(quote! { struct S<'db> { field: u32 } }).is_none());
        assert!(parse_tracked_item(quote! { fn query(db: &dyn Db) { #![123] } }).is_none());
    }

    #[test]
    fn preserve_inherent_method_bodies() {
        let body = quote! {
            #[allow(unused)]
            let this: Self = self;
            true
        };
        let Item::Impl(item) = parse_tracked_item(quote! {
            impl<'db> Ty<'db> {
                pub fn ordinary(&self) { self.run(); }
                #[salsa::tracked(returns(copy))]
                fn query(self, db: &'db dyn Db) -> bool { #body }
            }
        })
        .unwrap() else {
            panic!("unexpected item")
        };
        let [syn::ImplItem::Verbatim(_), syn::ImplItem::Fn(query)] = item.items.as_slice() else {
            panic!("expected an ordinary method and a tracked method");
        };
        let [syn::Stmt::Expr(syn::Expr::Verbatim(tokens), None)] = query.block.stmts.as_slice()
        else {
            panic!("expected a verbatim method body");
        };
        assert_eq!(tokens.to_string(), body.to_string());
    }

    #[test]
    fn parse_tracked_methods_with_inner_attributes() {
        let tokens = quote! {
            impl Ty {
                #[salsa::tracked]
                fn query(self, db: &dyn Db) -> u32 {
                    #![allow(unused)]
                    let x = 0;
                    1
                }
            }
        };
        let Item::Impl(item) = parse_tracked_item(tokens).unwrap() else {
            panic!()
        };
        let [syn::ImplItem::Fn(query)] = item.items.as_slice() else {
            panic!("expected a tracked method")
        };
        assert_eq!(query.attrs.len(), 2);
        assert!(matches!(
            query.block.stmts.as_slice(),
            [syn::Stmt::Expr(syn::Expr::Verbatim(_), None)]
        ));
    }

    #[test]
    fn preserve_ordinary_methods_in_mixed_impls() {
        let ordinary = quote! {
            #[inline]
            pub const fn f() -> Array<{ N + 1 }> { todo!() }
        };
        let Item::Impl(item) = parse_tracked_item(quote! {
            /// Documented impl.
            #[allow(dead_code)]
            impl Ty {
                #![allow(unused)]
                const VALUE: usize = { 1 };
                #ordinary
                generate! { more }
                type Output = u32;
                #[salsa::tracked]
                fn query(self, db: &dyn Db) -> u32 { Self::VALUE as u32 }
                generate_more!();
            }
        })
        .unwrap() else {
            panic!("unexpected item")
        };
        assert_eq!(item.attrs.len(), 3);
        let [
            syn::ImplItem::Const(_),
            syn::ImplItem::Verbatim(tokens),
            syn::ImplItem::Macro(_),
            syn::ImplItem::Type(_),
            syn::ImplItem::Fn(_),
            syn::ImplItem::Macro(_),
        ] = item.items.as_slice()
        else {
            panic!("unexpected impl items");
        };
        assert_eq!(tokens.to_string(), ordinary.to_string());
    }

    #[test]
    fn fall_back_for_trait_impls_and_parse_errors() {
        assert!(parse_tracked_item(quote! { impl Trait for Ty { fn f() {} } }).is_none());
        for invalid in [
            quote! { const VALUE: usize = ; },
            quote! { fn bad(,) {} },
            quote! { #[salsa::tracked] fn bad() { #![123] } },
            quote! { unfinished },
        ] {
            assert!(
                parse_tracked_item(quote! {
                    impl Ty { fn ordinary() {} #invalid }
                })
                .is_none(),
                "{invalid}"
            );
        }
    }
}
