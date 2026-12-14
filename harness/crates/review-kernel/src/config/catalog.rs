//! The plugin ids that config may name. The binary builds the catalog from its registry and the
//! v1 ids that it reserves for plugins still to come, so the kernel names no plugin and a new
//! plugin needs no kernel edit (ADR-0003, Q2).

use std::collections::{BTreeMap, BTreeSet};

use super::types::{PluginId, PluginKind};

/// The plugin ids of each kind that config may name. The built-in defaults turn every one on
/// except the opt-in plugins added with [`PluginIds::add_opt_in`], and require the ones added with
/// [`PluginIds::require`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginIds {
    known: BTreeMap<PluginKind, BTreeSet<PluginId>>,
    required: BTreeSet<(PluginKind, PluginId)>,
    opt_in: BTreeSet<(PluginKind, PluginId)>,
}

fn plugin_id(id: &str) -> PluginId {
    PluginId::try_from(id.to_string())
        .unwrap_or_else(|e| panic!("the plugin-id list holds a bad plugin id `{id}`: {e}"))
}

impl PluginIds {
    /// Adds a plugin that the built-in defaults turn on. Panics on an id that is not a plugin id,
    /// which is a bug in the composition root.
    pub fn add(&mut self, kind: PluginKind, id: &str) {
        self.known.entry(kind).or_default().insert(plugin_id(id));
    }

    /// Adds a plugin that the built-in defaults require. Nothing can disable it.
    pub fn require(&mut self, kind: PluginKind, id: &str) {
        self.add(kind, id);
        self.required.insert((kind, plugin_id(id)));
    }

    /// Adds a built-in plugin that config may name but the built-in defaults leave off until
    /// explicitly enabled with `plugins.<kind>.enable` or required. Panics on an id that is not a
    /// plugin id, which is a bug in the composition root.
    pub fn add_opt_in(&mut self, kind: PluginKind, id: &str) {
        self.add(kind, id);
        self.opt_in.insert((kind, plugin_id(id)));
    }

    /// Whether `id` of `kind` is off by default until explicitly enabled or required.
    pub fn is_opt_in(&self, kind: PluginKind, id: &PluginId) -> bool {
        self.opt_in.contains(&(kind, id.clone()))
    }

    /// The ids of `kind`, in id order.
    pub fn ids(&self, kind: PluginKind) -> impl Iterator<Item = &PluginId> {
        self.known.get(&kind).into_iter().flatten()
    }

    /// The required plugins, in kind and id order.
    pub fn required(&self) -> impl Iterator<Item = (PluginKind, &PluginId)> {
        self.required.iter().map(|(kind, id)| (*kind, id))
    }

    pub(crate) fn knows(&self, kind: PluginKind, id: &PluginId) -> bool {
        self.known.get(&kind).is_some_and(|ids| ids.contains(id))
    }

    /// Why `id` cannot appear under `plugins.<kind>`, or `None` when it can.
    pub(crate) fn refusal(&self, kind: PluginKind, id: &PluginId) -> Option<String> {
        if self.knows(kind, id) {
            return None;
        }
        let noun = kind.noun();
        if let Some(other) = PluginKind::ALL.into_iter().find(|&k| self.knows(k, id)) {
            return Some(format!(
                "`{id}` is a {}, not a {noun}; move it to `plugins.{}`",
                other.noun(),
                other.key()
            ));
        }
        let known: Vec<&str> = self.ids(kind).map(PluginId::as_str).collect();
        Some(if known.is_empty() {
            format!("`{id}` is not a known {noun}; this harness has no {noun} plugins")
        } else {
            format!(
                "`{id}` is not a known {noun}; the known ids are {}",
                known.join(", ")
            )
        })
    }
}
