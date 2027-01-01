//! Checks independent additions to Rust source.

use std::collections::BTreeSet;
use std::mem;

use syn::ext::IdentExt;
use syn::{Fields, File, Ident, ImplItem, Item, UseTree};
use unicode_normalization::UnicodeNormalization;

pub(super) struct Rust;

impl Rust {
    pub(super) fn merge(base: &str, sides: [&str; 2]) -> Option<String> {
        if sides
            .iter()
            .any(|side| side.len() > 512 * 1024 || side.len() <= base.len())
        {
            return None;
        }
        let gap = sides
            .into_iter()
            .map(|side| {
                base.split_inclusive('\n')
                    .zip(side.split_inclusive('\n'))
                    .take_while(|(a, b)| a == b)
                    .map(|(line, _)| line.len())
                    .sum::<usize>()
            })
            .min()?;
        let (prefix, suffix) = base.split_at(gap);
        let [left, right] = sides.map(|side| side.strip_prefix(prefix)?.strip_suffix(suffix));
        let mut additions = [left?, right?];
        additions.sort_unstable();
        if additions.iter().any(|part| !part.ends_with('\n')) {
            return None;
        }
        let merged = [prefix, additions[0], additions[1], suffix].concat();
        Self::validate(
            syn::parse_file(base).ok()?,
            syn::parse_file(&merged).ok()?,
            additions,
        )?;
        Some(merged)
    }

    fn validate(mut before: File, mut after: File, additions: [&str; 2]) -> Option<()> {
        let mut names = Names::default();
        if before.items.len() == after.items.len() {
            let (old, new) = before
                .items
                .iter_mut()
                .zip(&mut after.items)
                .find(|(a, b)| a != b)?;
            match (old, new) {
                (Item::Struct(a), Item::Struct(b)) => {
                    if a.attrs.iter().any(|attr| {
                        attr.path().get_ident().is_some_and(|id| {
                            matches!(Names::key(id).as_str(), "repr" | "cfg_attr")
                        })
                    }) {
                        return None;
                    }
                    let (Fields::Named(a), Fields::Named(b)) = (&mut a.fields, &mut b.fields)
                    else {
                        return None;
                    };
                    let old: Vec<_> = mem::take(&mut a.named).into_iter().collect();
                    let new: Vec<_> = mem::take(&mut b.named).into_iter().collect();
                    Self::inserted(&old, &new, additions, |s| {
                        let fields =
                            syn::parse_str::<syn::FieldsNamed>(&format!("{{{s}}}")).ok()?;
                        Some(fields.named.into_iter().collect())
                    })?;
                    for field in &new {
                        names.add(field.ident.as_ref()?)?;
                    }
                }
                (Item::Impl(a), Item::Impl(b)) if a.trait_.is_none() => {
                    let old = mem::take(&mut a.items);
                    let new = mem::take(&mut b.items);
                    Self::inserted(&old, &new, additions, |s| {
                        let block =
                            syn::parse_str::<syn::ItemImpl>(&format!("impl T {{{s}}}")).ok()?;
                        block
                            .items
                            .iter()
                            .all(|i| matches!(i, ImplItem::Fn(_)))
                            .then_some(block.items)
                    })?;
                    names.methods(&new)?;
                    let receiver = Names::receiver(a)?;
                    for item in &after.items {
                        if let Item::Impl(other) = item
                            && other.trait_.is_none()
                            && Names::receiver(other)? == receiver
                        {
                            names.methods(&other.items)?;
                        }
                    }
                }
                _ => return None,
            }
        } else {
            let old = mem::take(&mut before.items);
            let new = mem::take(&mut after.items);
            Self::inserted(&old, &new, additions, |s| {
                let file = syn::parse_str::<File>(s).ok()?;
                (file.attrs.is_empty() && !file.items.iter().any(|i| matches!(i, Item::Impl(_))))
                    .then_some(file.items)
            })?;
            for item in &new {
                names.item(item)?;
            }
        }
        (before == after).then_some(())
    }

    fn inserted<T: Eq>(
        old: &[T],
        new: &[T],
        additions: [&str; 2],
        parse: impl Fn(&str) -> Option<Vec<T>>,
    ) -> Option<()> {
        let start = old.iter().zip(new).take_while(|(a, b)| a == b).count();
        let mut rest = &new[start..];
        for part in additions {
            let items = parse(part)?;
            if items.is_empty() {
                return None;
            }
            rest = rest.strip_prefix(items.as_slice())?;
        }
        (rest == &old[start..]).then_some(())
    }
}

#[derive(Default)]
struct Names(BTreeSet<String>);

impl Names {
    fn key(ident: &Ident) -> String {
        ident.unraw().to_string().nfc().collect()
    }

    fn receiver(block: &syn::ItemImpl) -> Option<String> {
        let syn::Type::Path(ty) = block.self_ty.as_ref() else {
            return None;
        };
        Some(Self::key(&ty.path.segments.last()?.ident))
    }

    fn add(&mut self, ident: &Ident) -> Option<()> {
        let key = Self::key(ident);
        (key != "_" && self.0.insert(key)).then_some(())
    }

    fn methods(&mut self, items: &[ImplItem]) -> Option<()> {
        for item in items {
            self.add(match item {
                ImplItem::Fn(f) => &f.sig.ident,
                ImplItem::Const(c) => &c.ident,
                ImplItem::Type(t) => &t.ident,
                _ => return None,
            })?;
        }
        Some(())
    }

    fn item(&mut self, item: &Item) -> Option<()> {
        self.add(match item {
            Item::Fn(f) => &f.sig.ident,
            Item::Struct(s) => &s.ident,
            Item::Enum(e) => &e.ident,
            Item::Type(t) => &t.ident,
            Item::Mod(m) => &m.ident,
            Item::Const(c) => &c.ident,
            Item::Static(s) => &s.ident,
            Item::Trait(t) => &t.ident,
            Item::Impl(_) => return Some(()),
            Item::Use(u) => return self.import(&u.tree),
            _ => return None,
        })
    }

    fn import(&mut self, tree: &UseTree) -> Option<()> {
        match tree {
            UseTree::Path(p) => self.import(&p.tree),
            UseTree::Name(n) if n.ident != "self" => self.add(&n.ident),
            UseTree::Rename(r) => self.add(&r.rename),
            UseTree::Group(g) => g.items.iter().try_for_each(|t| self.import(t)),
            _ => None,
        }
    }
}
