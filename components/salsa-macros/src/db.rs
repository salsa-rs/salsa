use proc_macro2::TokenStream;
use syn::parse::Nothing;

use crate::token_stream_with_error;

pub(crate) fn db(
    args: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    let _nothing = syn::parse_macro_input!(args as Nothing);
    let item = parse_macro_input!(input as syn::Item);
    let db_macro = DbMacro;
    match db_macro.try_db(item) {
        Ok(v) => crate::debug::dump_tokens("db", v).into(),
        Err(e) => token_stream_with_error(input, e),
    }
}

struct DbMacro;

#[allow(non_snake_case)]
impl DbMacro {
    fn try_db(self, input: syn::Item) -> syn::Result<TokenStream> {
        match input {
            syn::Item::Struct(mut input) => {
                let has_storage_impl = self.has_storage_impl(&mut input)?;
                Ok(quote! {
                    #has_storage_impl
                    #input
                })
            }
            syn::Item::Trait(mut input) => {
                let name = &input.ident;
                input.items.push(syn::parse_quote! {
                    fn __caster(&self) -> ::salsa::plumbing::Caster<dyn #name>;
                });
                Ok(quote! {
                    #input
                    impl ::std::ops::Deref for dyn #name {
                        type Target = ::salsa::plumbing::StorageCore;
                        #[inline(always)]
                        fn deref(&self) -> &Self::Target { ::salsa::plumbing::as_storage(self) }
                    }
                })
            }
            syn::Item::Impl(mut input) => {
                let (path, _) = input.trait_.as_ref().unwrap();
                input.items.push(syn::parse_quote! {
                    fn __caster(&self) -> ::salsa::plumbing::Caster<dyn #path> {
                        |db| (db as &dyn ::core::any::Any).downcast_ref::<Self>().expect("wrong database type")
                    }
                });
                Ok(quote! { #input })
            }
            _ => Err(syn::Error::new_spanned(
                input,
                "`db` must be applied to a struct, trait, or impl",
            )),
        }
    }

    fn has_storage_impl(&self, input: &mut syn::ItemStruct) -> syn::Result<TokenStream> {
        let db = &input.ident;

        if let Some(attr) = input
            .attrs
            .iter()
            .find(|attr| !attr.path().is_ident("doc") && !attr.path().is_ident("derive"))
        {
            // If we allow proc macros, they could transform the database struct, undermining our safety.
            return Err(syn::Error::new_spanned(
                attr,
                "disallowed attribute on database struct. Only doc comments and `derive` are allowed",
            ));
        };
        input.attrs.push(syn::parse_quote!(#[repr(C)]));
        let syn::Fields::Named(fields) = &input.fields else {
            return Err(syn::Error::new_spanned(
                &input.ident,
                "database struct must be a braced struct (`{}`)",
            ));
        };
        if fields.named.is_empty() {
            return Err(syn::Error::new_spanned(
                &input.ident,
                "the first field of the database struct must be a Salsa database",
            ));
        }
        let super_db_field_name = &fields.named[0].ident;

        Ok(quote! {
            ::salsa::impl_database_layout!(#db, #super_db_field_name);
        })
    }
}
