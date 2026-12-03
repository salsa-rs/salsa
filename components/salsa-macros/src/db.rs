use proc_macro2::TokenStream;
use syn::parse::Nothing;

use crate::hygiene::Hygiene;
use crate::token_stream_with_error;

pub(crate) fn db(
    args: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    let _nothing = syn::parse_macro_input!(args as Nothing);
    let hygiene = Hygiene::from1(&input);
    let item = parse_macro_input!(input as syn::Item);
    let db_macro = DbMacro { hygiene };
    match db_macro.try_db(item) {
        Ok(v) => crate::debug::dump_tokens("db", v).into(),
        Err(e) => token_stream_with_error(input, e),
    }
}

struct DbMacro {
    hygiene: Hygiene,
}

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
            _ => Err(syn::Error::new_spanned(
                input,
                "`db` must be applied to a struct, trait, or impl",
            )),
        }
    }

    fn has_storage_impl(&self, input: &mut syn::ItemStruct) -> syn::Result<TokenStream> {
        let db = &input.ident;
        let zalsa = self.hygiene.ident("zalsa");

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
        let super_db_field_ty = &fields.named[0].ty;

        Ok(quote! {
            #[allow(clippy::all)]
            #[allow(dead_code)]
            const _: () = {
                use ::salsa::plumbing as #zalsa;

                // SAFETY:
                // For the direct parent, it is our first field, we are `#[repr(C)]`, and we don't override `parent()` and `parent_mut()`.
                // For an indirect ancestor, this follows transitively.
                unsafe impl<Ancestor> #zalsa::InheritsDb<Ancestor> for #db
                where
                    #super_db_field_ty: #zalsa::InheritsDb<Ancestor>,
                {}

                impl #zalsa::Deref for #db {
                    type Target = #super_db_field_ty;
                    #[inline(always)]
                    fn deref(&self) -> &Self::Target {
                        &self.#super_db_field_name
                    }
                }

                impl #zalsa::DerefMut for #db {
                    #[inline(always)]
                    fn deref_mut(&mut self) -> &mut Self::Target {
                        &mut self.#super_db_field_name
                    }
                }
            };
        })
    }
}
