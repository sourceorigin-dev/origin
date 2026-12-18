//! Checks independent additions to Rust source.

use std::collections::BTreeSet;

use syn::ext::IdentExt;
use syn::parse::Parser;

use super::{Driver, Insertion};

pub(super) struct Rust;

impl Rust {
    fn within_budget(source: &str) -> bool {
        let mut word = false;
        let mut tokens = 0;
        for byte in source.bytes() {
            let identifier = byte.is_ascii_alphanumeric() || byte == b'_';
            if !(byte.is_ascii_whitespace() || word && identifier) {
                tokens += 1;
                if tokens > 128 {
                    return false;
                }
            }
            word = identifier;
        }
        true
    }

    fn fields(item: &syn::Item) -> Option<&syn::FieldsNamed> {
        let syn::Item::Struct(item) = item else {
            return None;
        };
        let syn::Fields::Named(fields) = &item.fields else {
            return None;
        };
        (item.attrs.is_empty() && fields.named.iter().all(|field| field.attrs.is_empty()))
            .then_some(fields)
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
            .any(|s| !s.ends_with('\n') || s.contains(['/', '#', '!']))
            || !Self::within_budget(merged)
        {
            return None;
        }
        let mut added = BTreeSet::new();
        for line in additions.into_iter().flat_map(str::lines) {
            let field = syn::Field::parse_named
                .parse_str(line.trim().strip_suffix(',')?)
                .ok()?;
            if !added.insert(field.ident?.unraw().to_string()) {
                return None;
            }
        }
        let before = syn::parse_file(base).ok()?;
        let after = syn::parse_file(merged).ok()?;
        if !before.attrs.is_empty() || before.items.len() != after.items.len() {
            return None;
        }
        for (old, new) in before.items.iter().zip(&after.items) {
            let (Some(a), Some(b)) = (Self::fields(old), Self::fields(new)) else {
                continue;
            };
            if b.named.len() != a.named.len() + added.len() {
                continue;
            }
            let mut names = BTreeSet::new();
            for field in &b.named {
                if !names.insert(field.ident.as_ref()?.unraw().to_string()) {
                    return None;
                }
            }
            return added.is_subset(&names).then_some(());
        }
        None
    }
}
