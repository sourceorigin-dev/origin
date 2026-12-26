//! Checks independent additions to Rust source.

use std::collections::BTreeSet;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::ext::IdentExt;
use syn::parse::Parser;
use unicode_normalization::UnicodeNormalization;

use super::{Driver, Insertion};

pub(super) struct Rust;

impl Rust {
    fn bounded(input: TokenStream) -> Option<TokenStream> {
        let mut pending = vec![input.clone()];
        let mut remaining = 128_usize;
        while let Some(stream) = pending.pop() {
            for token in stream {
                remaining = remaining.checked_sub(1)?;
                if let TokenTree::Group(group) = token {
                    pending.push(group.stream());
                }
            }
        }
        Some(input)
    }

    fn fields(tokens: TokenStream) -> Option<syn::FieldsNamed> {
        let item = syn::parse2::<syn::ItemStruct>(Self::bounded(tokens)?).ok()?;
        let syn::Fields::Named(fields) = item.fields else {
            return None;
        };
        let mut attrs = item
            .attrs
            .iter()
            .chain(fields.named.iter().flat_map(|f| &f.attrs));
        attrs
            .all(|attr| attr.path().is_ident("doc"))
            .then_some(fields)
    }

    fn changed_group(base: &str, merged: &str) -> Option<[TokenStream; 2]> {
        let mut header = Vec::new();
        let old = base.parse::<TokenStream>().ok()?;
        let new = merged.parse::<TokenStream>().ok()?;
        if old.clone().into_iter().count() != new.clone().into_iter().count() {
            return None;
        }
        for (a, b) in old.into_iter().zip(new) {
            match (&a, &b) {
                (TokenTree::Group(left), TokenTree::Group(right))
                    if left.delimiter() == Delimiter::Brace
                        && right.delimiter() == Delimiter::Brace =>
                {
                    if left.stream().into_iter().count() != right.stream().into_iter().count() {
                        return Some(
                            [a, b].map(|body| header.iter().cloned().chain([body]).collect()),
                        );
                    }
                    header.clear();
                }
                (TokenTree::Punct(p), _) if p.as_char() == ';' => header.clear(),
                _ => header.push(a),
            }
        }
        None
    }

    fn key(ident: &syn::Ident) -> String {
        ident.unraw().to_string().nfc().collect()
    }
}

impl Driver for Rust {
    fn extension(&self) -> &'static str {
        "rs"
    }

    fn validate(&self, insertion: &Insertion<'_>) -> Option<()> {
        let Insertion {
            base,
            gap: _,
            merged,
            additions,
        } = *insertion;
        if additions
            .iter()
            .any(|s| !s.ends_with('\n') || s.contains(['/', '#', '!']) || s.trim().is_empty())
        {
            return None;
        }
        let [before, after] = Self::changed_group(base, merged)?;
        let [before, after] = [Self::fields(before)?, Self::fields(after)?];
        let mut added = BTreeSet::new();
        for line in additions.into_iter().flat_map(str::lines) {
            let tokens = line.trim().strip_suffix(',')?.parse().ok()?;
            let field = syn::Field::parse_named
                .parse2(Self::bounded(tokens)?)
                .ok()?;
            if !added.insert(Self::key(&field.ident?)) {
                return None;
            }
        }
        if after.named.len() != before.named.len() + added.len() {
            return None;
        }
        let mut names = BTreeSet::new();
        for field in after.named {
            let name = Self::key(&field.ident?);
            if name == "_"
                || added.contains(&name) && !field.attrs.is_empty()
                || !names.insert(name)
            {
                return None;
            }
        }
        added.is_subset(&names).then_some(())
    }
}
