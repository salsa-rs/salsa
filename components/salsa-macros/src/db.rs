use proc_macro2::TokenStream;
use syn::ext::IdentExt;
use syn::parse::Nothing;

use crate::hygiene::Hygiene;
use crate::token_stream_with_error;

// Source:
//
// #[salsa::db]
// pub struct Database {
//    storage: salsa::Storage<Self>,
// }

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
            syn::Item::Struct(input) => {
                let has_storage_impl = self.has_storage_impl(&input)?;
                Ok(quote! {
                    #has_storage_impl
                    #input
                })
            }
            syn::Item::Trait(input) => Ok(self.db_trait(input)),
            syn::Item::Impl(mut input) => {
                self.add_salsa_view_method_impl(&mut input)?;
                Ok(quote! {
                    #input
                })
            }
            _ => Err(syn::Error::new_spanned(
                input,
                "`db` must be applied to a struct, trait, or impl",
            )),
        }
    }

    fn find_storage_field(&self, input: &syn::ItemStruct) -> syn::Result<syn::Ident> {
        let storage = "storage";
        for field in input.fields.iter() {
            if let Some(i) = &field.ident {
                if i.unraw() == storage {
                    return Ok(i.clone());
                }
            } else {
                return Err(syn::Error::new_spanned(
                    field,
                    "database struct must be a braced struct (`{}`) with a field named `storage`",
                ));
            }
        }

        Err(syn::Error::new_spanned(
            &input.ident,
            "database struct must be a braced struct (`{}`) with a field named `storage`",
        ))
    }

    fn has_storage_impl(&self, input: &syn::ItemStruct) -> syn::Result<TokenStream> {
        let storage = self.find_storage_field(input)?;
        let db = &input.ident;
        let zalsa = self.hygiene.ident("zalsa");

        // Span the parentheses so type errors point at the field. Keep `self` at
        // the call site in case another macro supplied the field name.
        let field = quote!(self.#storage);
        let field_ref = quote_spanned!(storage.span()=> &(#field));
        let field_mut = quote_spanned!(storage.span()=> &mut (#field));

        Ok(quote! {
            #[allow(clippy::all)]
            #[allow(dead_code)]
            const _: () = {
                use salsa::plumbing as #zalsa;

                // SAFETY: The patterns ensure `storage` is a field of `Self`, since
                // field access alone can follow `Deref`. Its `StorageField`
                // implementation guarantees both methods borrow the same storage.
                unsafe impl #zalsa::HasStorage for #db {
                    #[inline(always)]
                    fn storage(&self) -> &#zalsa::Storage<Self> {
                        let Self { #storage: _, .. } = self;
                        <Self as #zalsa::HasStorage>::storage_from_field(#field_ref)
                    }

                    #[inline(always)]
                    fn storage_mut(&mut self) -> &mut #zalsa::Storage<Self> {
                        let Self { #storage: _, .. } = self;
                        <Self as #zalsa::HasStorage>::storage_from_field_mut(#field_mut)
                    }
                }
            };
        })
    }

    fn db_trait(&self, mut input: syn::ItemTrait) -> TokenStream {
        let name = &input.ident;
        let vis = &input.vis;
        let helper = self.hygiene.ident(format!("__SalsaAs{}", name.unraw()));
        let db = self.hygiene.ident("Db");
        input.supertraits.push(parse_quote!(#helper));
        let comment = format!(" downcast `Self` to a [`dyn {name}`]");
        input.items.push(parse_quote! {
            #[doc = #comment]
            #[doc(hidden)]
            fn downcast(&self) -> &dyn #name where Self: Sized;
        });

        // The supertrait dispatches to the concrete database even when all
        // the caller has is a trait object. The blanket impl prevents a
        // database from supplying a cast for some other concrete type.
        quote! {
            #input

            #[doc(hidden)]
            #vis trait #helper {
                fn database_downcaster(&self) -> salsa::plumbing::DatabaseDownCaster<dyn #name>;
            }

            impl<#db: #name + 'static> #helper for #db {
                fn database_downcaster(&self) -> salsa::plumbing::DatabaseDownCaster<dyn #name> {
                    |ptr| ptr.cast::<#db>()
                }
            }

            // SAFETY: Dispatch through the supertrait selects the blanket
            // impl for the concrete database, which restores its pointer
            // type before coercing it to this view.
            unsafe impl salsa::plumbing::DatabaseView for dyn #name {
                fn downcaster(&self) -> salsa::plumbing::DatabaseDownCaster<Self> {
                    // A later attribute could remove the supertrait. Require a
                    // real upcast here. A reference could coerce via `Deref`.
                    let _: *const dyn #helper = self as *const Self;
                    #helper::database_downcaster(self)
                }
            }
        }
    }

    fn add_salsa_view_method_impl(&self, input: &mut syn::ItemImpl) -> syn::Result<()> {
        let Some((TraitPath, _)) = &input.trait_ else {
            return Err(syn::Error::new_spanned(
                &input.self_ty,
                "impl must be on a trait",
            ));
        };

        input.items.push(parse_quote! {
            #[doc(hidden)]
            #[inline(always)]
            fn downcast(&self) -> &dyn #TraitPath where Self: Sized {
                self
            }
        });
        Ok(())
    }
}
