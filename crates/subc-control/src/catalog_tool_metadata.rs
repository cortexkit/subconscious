use std::collections::BTreeMap;

use subc_protocol::hooks::ModuleHooks;

use crate::CatalogEntry;

impl CatalogEntry {
    /// Mirrors the module's `hooks` declaration, also one that can't be read.
    #[must_use]
    pub fn with_hooks(mut self, hooks: Option<ModuleHooks>) -> Self {
        self.hooks = hooks;
        self
    }

    /// Mirrors the manifest's accepted tool tags.
    #[must_use]
    pub fn with_tool_tags(mut self, tool_tags: BTreeMap<String, Vec<String>>) -> Self {
        self.tool_tags = tool_tags;
        self
    }
}
