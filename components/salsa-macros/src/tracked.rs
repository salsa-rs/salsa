use proc_macro2::{Delimiter, Group, TokenStream, TokenTree};
use syn::Item;
use syn::parse::{ParseStream, Parser};
use syn::spanned::Spanned;

use crate::token_stream_with_error;

pub(crate) fn tracked(
    args: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    let item = if let Some(item) = parse_inherent_impl(input.clone().into()) {
        Item::Impl(item)
    } else if let Some(function) = parse_tracked_fn(input.clone().into()) {
        Item::Fn(function)
    } else {
        parse_macro_input!(input as Item)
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

/// Salsa inspects a free function's signature and copies its body into the
/// generated inner function. Keep the statements as tokens so we can still
/// scan their identifiers for hygiene without building an expression tree.
fn parse_tracked_fn(input: TokenStream) -> Option<syn::ItemFn> {
    let mut tokens: Vec<_> = input.into_iter().collect();
    let TokenTree::Group(body) = tokens.pop()? else {
        return None;
    };
    if body.delimiter() != Delimiter::Brace {
        return None;
    }

    // Let syn parse the full signature, including attributes and where clauses.
    tokens.push(TokenTree::Group(Group::new(
        Delimiter::Brace,
        TokenStream::new(),
    )));
    let mut item = syn::parse2::<syn::ItemFn>(tokens.into_iter().collect()).ok()?;
    if matches!(item.sig.inputs.first(), Some(syn::FnArg::Receiver(_))) {
        return None;
    }

    // syn moves inner attributes onto the function. Fall back to the full
    // parser so that attribute filtering still sees them.
    let stmts = body.stream();
    let mut prefix = stmts.clone().into_iter();
    if matches!(prefix.next(), Some(TokenTree::Punct(p)) if p.as_char() == '#')
        && matches!(prefix.next(), Some(TokenTree::Punct(p)) if p.as_char() == '!')
    {
        return None;
    }

    item.block.brace_token = syn::token::Brace(body.delim_span());
    item.block
        .stmts
        .push(syn::Stmt::Expr(syn::Expr::Verbatim(stmts), None));
    Some(item)
}

/// Only tracked methods use the self-type and lifetime rewrites. Preserve
/// ordinary methods as tokens, so we never parse their bodies as expressions.
fn parse_inherent_impl(input: TokenStream) -> Option<syn::ItemImpl> {
    // An impl can start with an outer attribute, including a doc comment.
    let mut tokens = input.into_iter().peekable();
    if !matches!(tokens.peek(), Some(TokenTree::Ident(ident)) if ident == "impl")
        && !matches!(tokens.peek(), Some(TokenTree::Punct(p)) if p.as_char() == '#')
    {
        return None;
    }

    let mut header: Vec<_> = tokens.collect();
    let TokenTree::Group(body) = header.pop()? else {
        return None;
    };
    if body.delimiter() != Delimiter::Brace {
        return None;
    }
    // Let syn parse the impl header, including the generic parameters and
    // where clause, without descending into the methods.
    let mut shell = Group::new(Delimiter::Brace, TokenStream::new());
    shell.set_span(body.span());
    header.push(TokenTree::Group(shell));
    let mut item = syn::parse2::<syn::ItemImpl>(header.into_iter().collect()).ok()?;
    if item.trait_.is_some() {
        return None;
    }

    let parse_body = |input: ParseStream<'_>| {
        item.attrs.extend(input.call(syn::Attribute::parse_inner)?);
        while !input.is_empty() {
            item.items.push(parse_impl_item(input)?);
        }
        Ok(item)
    };
    // On failure, let the normal parser report errors against the original input.
    parse_body.parse2(body.stream()).ok()
}

fn parse_impl_item(input: ParseStream<'_>) -> syn::Result<syn::ImplItem> {
    // Probe on a fork so syn can still parse the whole item from its first attribute.
    let ahead = input.fork();
    let attrs = ahead.call(syn::Attribute::parse_outer)?;
    if attrs.iter().any(crate::tracked_impl::is_tracked_attr) {
        return input.parse();
    }

    ahead.parse::<syn::Visibility>()?;
    ahead.parse::<Option<syn::Token![default]>>()?;
    if ahead.parse::<syn::Signature>().is_err() || !ahead.peek(syn::token::Brace) {
        return input.parse();
    }
    ahead.parse::<Group>()?;

    // Copy the original method, including the body as a single token tree.
    let mut method = TokenStream::new();
    while input.cursor() != ahead.cursor() {
        method.extend([input.parse::<TokenTree>()?]);
    }
    Ok(syn::ImplItem::Verbatim(method))
}

#[cfg(test)]
mod tests {
    use super::{parse_inherent_impl, parse_tracked_fn};

    #[test]
    fn preserve_query_body_as_tokens() {
        let body = quote! {
            let x = input.value(db);
            x + 1
        };
        let item = parse_tracked_fn(quote! {
            pub fn query(db: &dyn Db, input: Input) -> u32 { #body }
        })
        .unwrap();
        let [syn::Stmt::Expr(syn::Expr::Verbatim(tokens), None)] = item.block.stmts.as_slice()
        else {
            panic!("expected a verbatim body");
        };
        assert_eq!(tokens.to_string(), body.to_string());
    }

    #[test]
    fn fall_back_for_receivers_and_inner_attributes() {
        assert!(parse_tracked_fn(quote! { fn query(self, db: &dyn Db) {} }).is_none());
        assert!(parse_tracked_fn(quote! { fn query(db: &dyn Db) { #![allow(unused)] } }).is_none());
    }

    #[test]
    fn only_parse_tracked_method_bodies() {
        let item = parse_inherent_impl(quote! {
            impl<'db> Ty<'db> {
                pub fn ordinary(&self) { self.run(); }
                #[salsa::tracked(returns(copy))]
                fn query(self, db: &'db dyn Db) -> bool { true }
            }
        })
        .unwrap();
        assert!(matches!(
            item.items.as_slice(),
            [syn::ImplItem::Verbatim(_), syn::ImplItem::Fn(_)]
        ));
    }

    #[test]
    fn preserve_ordinary_methods_in_mixed_impls() {
        let ordinary = quote! {
            #[inline]
            pub const fn f() -> Array<{ N + 1 }> { todo!() }
        };
        let item = parse_inherent_impl(quote! {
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
        .unwrap();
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
        assert!(parse_inherent_impl(quote! { impl Trait for Ty { fn f() {} } }).is_none());
        for invalid in [
            quote! { const VALUE: usize = ; },
            quote! { fn bad(,) {} },
            quote! { #[salsa::tracked] fn bad() { let = 1; } },
            quote! { unfinished },
        ] {
            assert!(
                parse_inherent_impl(quote! {
                    impl Ty { fn ordinary() {} #invalid }
                })
                .is_none(),
                "{invalid}"
            );
        }
    }
}
