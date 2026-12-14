use proc_macro2::{Delimiter, Group, TokenStream, TokenTree};
use syn::Item;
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
    // This entry point also handles tracked functions and structs. Avoid
    // collecting their tokens or trying to parse them as an impl.
    let mut tokens = input.into_iter().peekable();
    if !matches!(tokens.peek(), Some(TokenTree::Ident(ident)) if ident == "impl") {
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

    // Only take this path for impls consisting of methods. Fall back to the
    // regular parser if a brace group is not the end of a method signature.
    let mut prefix = TokenStream::new();
    for token in body.stream() {
        if let TokenTree::Group(group) = &token
            && group.delimiter() == Delimiter::Brace
        {
            let method_header = syn::parse2::<syn::ImplItemFn>(quote!(#prefix {})).ok()?;
            prefix.extend([token]);
            let method = std::mem::take(&mut prefix);
            if method_header
                .attrs
                .iter()
                .any(crate::tracked_impl::is_tracked_attr)
            {
                item.items.push(syn::parse2(method).ok()?);
            } else {
                item.items.push(syn::ImplItem::Verbatim(method));
            }
        } else {
            prefix.extend([token]);
        }
    }
    prefix.is_empty().then_some(item)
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
    fn fall_back_for_trait_impls_and_other_items() {
        assert!(parse_inherent_impl(quote! { impl Trait for Ty { fn f() {} } }).is_none());
        assert!(
            parse_inherent_impl(quote! {
                impl Ty {
                    const VALUE: usize = { 1 };
                    fn f() {}
                }
            })
            .is_none()
        );
        assert!(
            parse_inherent_impl(quote! {
                impl Ty {
                    fn f() -> Array<{ N + 1 }> { todo!() }
                }
            })
            .is_none()
        );
    }
}
