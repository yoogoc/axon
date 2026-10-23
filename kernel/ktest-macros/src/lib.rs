use proc_macro::TokenStream;
use quote::quote;
use syn::{ItemFn, LitStr, ReturnType, parse_macro_input};

#[proc_macro_attribute]
pub fn ktest(args: TokenStream, input: TokenStream) -> TokenStream {
    let function = parse_macro_input!(input as ItemFn);
    match expand(args.into(), function) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}
fn expand(
    args: proc_macro2::TokenStream,
    function: ItemFn,
) -> syn::Result<proc_macro2::TokenStream> {
    let signature = &function.sig;
    if signature.asyncness.is_some()
        || signature.unsafety.is_some()
        || signature.abi.is_some()
        || !signature.inputs.is_empty()
        || !signature.generics.params.is_empty()
        || !matches!(signature.output, ReturnType::Default)
    {
        return Err(syn::Error::new_spanned(
            signature,
            "ktest requires a safe fn() without generics or a return annotation",
        ));
    }
    let expected = if args.is_empty() {
        quote!(None)
    } else {
        let argument: syn::MetaNameValue = syn::parse2(args)?;
        if !argument.path.is_ident("should_panic") {
            return Err(syn::Error::new_spanned(
                argument.path,
                "expected should_panic = \"message substring\"",
            ));
        }
        let value = argument.value;
        let text: LitStr = syn::parse2(quote!(#value))?;
        if text.value().is_empty() {
            return Err(syn::Error::new_spanned(
                text,
                "panic substring must not be empty",
            ));
        }
        quote!(Some(#text))
    };
    let name = &signature.ident;
    Ok(quote! {
        #function
        axon_hal::register_ktest!(#name, #expected);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_test_signatures_and_expected_panic_messages() {
        let function: ItemFn = syn::parse_quote!(
            fn sample() {}
        );
        assert!(expand(quote!(), function.clone()).is_ok());
        assert!(expand(quote!(should_panic = "expected"), function.clone()).is_ok());
        assert!(expand(quote!(should_panic = ""), function.clone()).is_err());
        assert!(expand(quote!(unexpected = "x"), function).is_err());
        for function in [
            syn::parse_quote!(
                async fn f() {}
            ),
            syn::parse_quote!(
                fn f(x: u64) {}
            ),
            syn::parse_quote!(
                unsafe fn f() {}
            ),
            syn::parse_quote!(
                fn f<T>() {}
            ),
        ] {
            assert!(expand(quote!(), function).is_err());
        }
    }
}
