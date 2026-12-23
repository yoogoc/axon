//! Build-time plugin declarations. TOML and the parser stay on the host.

use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::quote;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Component, Path, PathBuf},
};
use syn::{Error, ItemStruct, LitStr, Token, bracketed, parse::Parser, parse_macro_input};

/// Check a plugin struct against `plugin.toml` relative to its Cargo package.
/// `manifest` selects another package-relative path for multi-plugin packages.
/// The generated `PLUGIN_NAME`, `INJECT`, `PROVIDE` and `INTERCEPT` constants
/// preserve the attribute order and realmd's `?key` spelling for optional dependencies.
/// Omitted lists mean empty, not unchecked. Protocols are specified in TOML.
///
/// ```
/// use axon_plugin_macros::plugin;
/// #[plugin(name = "netd", manifest = "tests/netd/plugin.toml",
///          inject = ["dev.net", "?telemetry"], provide = ["net.socket"],
///          intercept = ["fs"])]
/// struct Net;
/// assert_eq!(Net::PLUGIN_NAME, "netd");
/// assert_eq!(Net::INJECT, &["dev.net", "?telemetry"]);
/// assert_eq!(Net::PROVIDE, &["net.socket"]);
/// assert_eq!(Net::INTERCEPT, &["fs"]);
/// ```
///
/// An optional dependency cannot silently become required.
/// ```compile_fail
/// use axon_plugin_macros::plugin;
/// #[plugin(name = "netd", manifest = "tests/netd/plugin.toml",
///          inject = ["dev.net", "telemetry"], provide = ["net.socket"])]
/// struct Net;
/// ```
///
/// A manifest-only export must also fail compilation.
/// ```compile_fail
/// use axon_plugin_macros::plugin;
/// #[plugin(name = "netd", manifest = "tests/netd/plugin.toml",
///          inject = ["dev.net", "?telemetry"])]
/// struct Net;
/// ```
#[proc_macro_attribute]
pub fn plugin(args: TokenStream, input: TokenStream) -> TokenStream {
    let item = parse_macro_input!(input as ItemStruct);
    expand(args.into(), item)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn expand(
    args: proc_macro2::TokenStream,
    item: ItemStruct,
) -> syn::Result<proc_macro2::TokenStream> {
    let mut name: Option<LitStr> = None;
    let mut manifest: Option<LitStr> = None;
    let (mut inject, mut provide, mut intercept) = (Vec::new(), Vec::new(), Vec::new());
    let mut seen = BTreeSet::new();
    syn::meta::parser(|meta| {
        let Some(arg) = meta.path.get_ident() else {
            return Err(meta.error("expected a plugin argument"));
        };
        if !seen.insert(arg.clone()) {
            return Err(meta.error("duplicate plugin argument"));
        }
        match arg.to_string().as_str() {
            "name" => name = Some(meta.value()?.parse()?),
            "manifest" => manifest = Some(meta.value()?.parse()?),
            "inject" | "provide" | "intercept" => {
                let content;
                let value = meta.value()?;
                bracketed!(content in value);
                let keys = content.parse_terminated(|input| input.parse::<LitStr>(), Token![,])?;
                let list = match arg.to_string().as_str() {
                    "inject" => &mut inject,
                    "provide" => &mut provide,
                    _ => &mut intercept,
                };
                list.extend(keys);
            }
            _ => return Err(meta.error("expected name, manifest, inject, provide or intercept")),
        }
        Ok(())
    })
    .parse2(args)?;
    let name = name.ok_or_else(|| Error::new(item.ident.span(), "missing plugin name"))?;
    let manifest = manifest.unwrap_or_else(|| LitStr::new("plugin.toml", Span::call_site()));
    let path = manifest.value();
    if Path::new(&path)
        .components()
        .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err(Error::new(
            manifest.span(),
            "expected a package-relative manifest path",
        ));
    }
    let dir = env::var_os("CARGO_MANIFEST_DIR")
        .ok_or_else(|| Error::new(manifest.span(), "missing CARGO_MANIFEST_DIR"))?;
    let error = |message: String| Error::new(manifest.span(), format!("{path}: {message}"));
    let source =
        fs::read_to_string(PathBuf::from(dir).join(&path)).map_err(|e| error(e.to_string()))?;
    let data: Manifest = toml::from_str(&source).map_err(|e| error(e.to_string()))?;
    if name.value().trim().is_empty() {
        return Err(Error::new(name.span(), "empty plugin name"));
    }
    if data.plugin.name != name.value() {
        return Err(Error::new(
            name.span(),
            format!("expected plugin name {:?} from {path}", data.plugin.name),
        ));
    }
    let imports = data
        .inject
        .iter()
        .map(|(key, service)| {
            let (protocol, optional) = match service {
                Service::Protocol(protocol) => (protocol, false),
                Service::Details { protocol, optional } => (protocol, optional.unwrap_or(false)),
            };
            quote! { (#key, #protocol, #optional) }
        })
        .collect::<Vec<_>>();
    check("inject", &inject, data.inject, &manifest)?;
    let exports = data
        .provide
        .iter()
        .map(|(key, service)| {
            let protocol = match service {
                Service::Protocol(protocol) | Service::Details { protocol, .. } => protocol,
            };
            quote! { (#key, #protocol) }
        })
        .collect::<Vec<_>>();
    check("provide", &provide, data.provide, &manifest)?;
    check("intercept", &intercept, data.intercept, &manifest)?;

    let ident = &item.ident;
    let (generics, ty, bounds) = item.generics.split_for_impl();
    // A proc macro's own file reads aren't tracked by Cargo. Record a rustc
    // dependency too, so a manifest-only edit triggers the same checks.
    Ok(quote! {
        #item
        const _: &str = ::core::include_str!(::core::concat!(::core::env!("CARGO_MANIFEST_DIR"), "/", #manifest));
        impl #generics #ident #ty #bounds {
            pub const PLUGIN_NAME: &'static str = #name;
            pub const INJECT: &'static [&'static str] = &[#(#inject),*];
            pub const IMPORTS: &'static [(&'static str, &'static str, bool)] = &[#(#imports),*];
            pub const PROVIDE: &'static [&'static str] = &[#(#provide),*];
            pub const EXPORTS: &'static [(&'static str, &'static str)] = &[#(#exports),*];
            pub const INTERCEPT: &'static [&'static str] = &[#(#intercept),*];
        }
    })
}

#[derive(Deserialize)]
struct Manifest {
    plugin: Plugin,
    #[serde(default)]
    inject: BTreeMap<String, Service>,
    #[serde(default)]
    provide: BTreeMap<String, Service>,
    #[serde(default)]
    intercept: BTreeMap<String, Service>,
}

#[derive(Deserialize)]
struct Plugin {
    name: String,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Service {
    Protocol(String),
    Details {
        protocol: String,
        optional: Option<bool>,
    },
}

fn check(
    section: &str,
    attrs: &[LitStr],
    mut services: BTreeMap<String, Service>,
    manifest: &LitStr,
) -> syn::Result<()> {
    let mut seen = BTreeSet::new();
    let path = manifest.value();
    for attr in attrs {
        let value = attr.value();
        let optional = value.starts_with('?');
        let key = value.strip_prefix('?').unwrap_or(&value);
        let error = |message: &str| {
            Error::new(
                attr.span(),
                format!("{path} [{section}] {value:?}: {message}"),
            )
        };
        if key.is_empty()
            || key.contains('?')
            || key.contains(char::is_whitespace)
            || key.contains(char::is_control)
        {
            return Err(error("invalid service key"));
        }
        if optional && section != "inject" {
            return Err(error("only injections may be optional"));
        }
        if !seen.insert(key.to_owned()) {
            return Err(error("duplicate service key"));
        }
        let service = services
            .remove(key)
            .ok_or_else(|| error("not in manifest"))?;
        let (protocol, flag) = match service {
            Service::Protocol(protocol) => (protocol, None),
            Service::Details { protocol, optional } => (protocol, optional),
        };
        if matches!(section, "provide" | "intercept") && flag.is_some() {
            return Err(error("only injections may specify optional"));
        }
        if flag.unwrap_or(false) != optional {
            return Err(error("optional flag disagrees with manifest"));
        }
        if !valid_protocol(&protocol) {
            return Err(error(
                "expected a versioned AXI protocol (package.Protocol@1)",
            ));
        }
    }
    if let Some(key) = services.keys().next() {
        return Err(Error::new(
            manifest.span(),
            format!("{path} [{section}] {key:?}: missing from #[plugin]"),
        ));
    }
    Ok(())
}

fn valid_protocol(protocol: &str) -> bool {
    let Some((name, version)) = protocol.split_once('@') else {
        return false;
    };
    name.contains('.')
        && name.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        && version.bytes().all(|b| b.is_ascii_digit())
        && version.parse::<std::num::NonZeroU16>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reject(args: proc_macro2::TokenStream, expected: &str) {
        let item = syn::parse_quote!(
            struct Plugin;
        );
        let error = expand(args, item).unwrap_err().to_string();
        assert!(
            error.contains(expected),
            "expected {expected:?} in {error:?}"
        );
    }

    #[test]
    fn reports_the_mismatched_section_and_key_in_both_directions() {
        let base = quote!(name = "netd", manifest = "tests/netd/plugin.toml");
        let imports = quote!(inject = ["?telemetry", "dev.net"]);
        reject(
            quote!(#base, inject = ["dev.net"]),
            "[inject] \"telemetry\": missing",
        );
        reject(
            quote!(#base, inject = ["typo"]),
            "[inject] \"typo\": not in manifest",
        );
        reject(
            quote!(#base, inject = ["?dev.net"]),
            "optional flag disagrees",
        );
        reject(
            quote!(#base, inject = ["telemetry"]),
            "optional flag disagrees",
        );
        reject(quote!(#base, #imports), "[provide] \"net.socket\": missing");
        reject(
            quote!(#base, #imports, provide = ["net.socket", "extra"]),
            "[provide] \"extra\": not in manifest",
        );
        reject(
            quote!(#base, #imports, provide = ["?net.socket"]),
            "only injections may be optional",
        );
    }

    #[test]
    fn rejects_ambiguous_or_unchecked_declarations() {
        let base = quote!(name = "netd", manifest = "tests/netd/plugin.toml");
        reject(
            quote!(#base, inject = ["dev.net", "?dev.net"]),
            "duplicate service key",
        );
        reject(quote!(#base, inject = ["?"]), "invalid service key");
        reject(
            quote!(#base, inject = [], inject = []),
            "duplicate plugin argument",
        );
        reject(
            quote!(#base, provides = []),
            "expected name, manifest, inject, provide or intercept",
        );
        reject(
            quote!(name = "wrong", manifest = "tests/netd/plugin.toml"),
            "expected plugin name \"netd\"",
        );
        reject(
            quote!(name = "netd", manifest = "missing/plugin.toml"),
            "missing/plugin.toml:",
        );
        reject(
            quote!(name = "netd", manifest = "../plugin.toml"),
            "package-relative",
        );
    }

    #[test]
    fn malformed_services_do_not_default_to_required_imports() {
        for entry in [
            "{ optional = true }",
            "{ protocol = 'p.S@1', optional = 'true' }",
            "{ protocol = 'p.S@1', optionl = true }",
            "'p.S@1'\nlog = 'p.S@2'",
        ] {
            let source = format!("[plugin]\nname = 'p'\n[inject]\nlog = {entry}");
            assert!(toml::from_str::<Manifest>(&source).is_err(), "{entry}");
        }
        for invalid in ["", "p.S", "p.S@0", "p.S@65536", "p..S@1", "@1"] {
            assert!(!valid_protocol(invalid));
        }
    }
}
