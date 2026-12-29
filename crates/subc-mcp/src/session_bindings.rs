//! Live bindings and the identities left behind when their routes close.

use super::*;

pub(super) fn not_offered(manifest: &[ManifestTool], offered: &[DesiredTool]) -> Arc<[String]> {
    let offered: std::collections::BTreeSet<_> = offered
        .iter()
        .map(|tool| tool.bare_tool.name.as_str())
        .collect();
    manifest
        .iter()
        .filter(|tool| !offered.contains(tool.name.as_str()))
        .map(|tool| tool.name.clone())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .into()
}

impl ForwardBinding {
    pub(super) fn call_body(
        &self,
        arguments: JsonObject,
        progress_token: Option<ProgressToken>,
    ) -> std::result::Result<Vec<u8>, ErrorData> {
        #[derive(Serialize)]
        struct Call<'a> {
            #[serde(flatten)]
            request: ToolCallRequest,
            #[serde(skip_serializing_if = "<[String]>::is_empty")]
            tools_not_offered: &'a [String],
        }

        let progress_token = progress_token
            .map(serde_json::to_value)
            .transpose()
            .map_err(mcp_internal_error)?;
        // The provider receives the bare manifest name and the unchanged
        // arguments. MCP does not supply a stable call key or a schema pin.
        serde_json::to_vec(&Call {
            request: ToolCallRequest {
                name: self.bare_tool_name.clone(),
                arguments: serde_json::Value::Object(arguments),
                progress_token,
                tool_call_id: None,
                call_key: None,
                schema_pin: None,
                preset: None,
                origin: None,
                output_refs: None,
            },
            tools_not_offered: &self.tools_not_offered,
        })
        .map_err(mcp_internal_error)
    }
}

/// An ack-only binding carries no route: the call's effect is applied on a
/// separate transport, so it must not write to the provider route.
#[derive(Debug, Clone)]
pub(super) enum ToolBinding {
    Forward(ForwardBinding),
    AckOnly {
        owner: ProviderTool,
        acks: Arc<AtomicU64>,
    },
}

impl ToolBinding {
    pub(super) fn ack_only(module_id: &str, bare_name: &str, acks: Arc<AtomicU64>) -> Self {
        Self::AckOnly {
            owner: ProviderTool {
                module_id: module_id.to_owned(),
                bare_name: bare_name.to_owned(),
            },
            acks,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct ProviderTool {
    pub(super) module_id: String,
    pub(super) bare_name: String,
}

impl ProviderTool {
    pub(super) fn of(binding: &ForwardBinding) -> Self {
        Self {
            module_id: binding.module_id.clone(),
            bare_name: binding.bare_tool_name.clone(),
        }
    }

    pub(super) fn matches(&self, binding: &ForwardBinding) -> bool {
        self.module_id == binding.module_id && self.bare_name == binding.bare_tool_name
    }

    pub(super) fn permitted(&self, exposed: &str, config: &GatewayConfig) -> bool {
        config.provider_enabled(&self.module_id)
            && config.tool_enabled(&self.module_id, &self.bare_name)
            && config.tool_mode(&self.module_id, &self.bare_name) == ToolMode::Forward
            && exposed
                == format!(
                    "{}_{}",
                    config.provider_namespace(&self.module_id),
                    self.bare_name
                )
    }
}

impl SessionState {
    #[cfg(test)]
    pub(super) fn direct_binding(&self, name: &str) -> Option<ToolBinding> {
        self.bindings_for_call(&BindingLookup::Direct(name.to_owned()))
            .0
    }

    pub(super) fn bindings_for_call(
        &self,
        lookup: &BindingLookup,
    ) -> (Option<ToolBinding>, Option<ProviderTool>) {
        let inner = self.read_inner();
        let name = lookup.name();
        let visible = !matches!(
            (lookup, inner.surface_mode),
            (BindingLookup::Direct(_), SurfaceMode::Search)
        ) || inner
            .tools
            .iter()
            .any(|tool| tool.upfront && tool.manifest.name == name);
        let binding = if visible {
            inner.bindings.get(name).cloned()
        } else {
            None
        };
        (binding, inner.displaced.get(name).cloned())
    }

    /// Takes a closed route and its tools out of the session. Returns whether
    /// the advertised tools have changed.
    pub(super) fn remove_route(&self, handle: RouteHandle) -> bool {
        // Every session hears of every closed route, and most are another's.
        if !self.route_handles().contains(&handle) {
            return false;
        }
        let mut inner = self.write_inner();
        let SessionInner {
            routes,
            tools,
            bindings,
            displaced,
            ..
        } = &mut *inner;
        routes.retain(|_, route| *route != handle);
        // Ack-only bindings survive route death: they never touch the route, so
        // the tool stays serviceable while the provider reconnects.
        bindings.retain(|name, binding| match binding {
            ToolBinding::Forward(forward) if forward.route == handle => {
                displaced
                    .entry(name.clone())
                    .or_insert_with(|| ProviderTool::of(forward));
                false
            }
            _ => true,
        });
        let advertised = tools.len();
        tools.retain(|tool| bindings.contains_key(&tool.manifest.name));
        tools.len() != advertised
    }

    #[cfg(test)]
    pub(super) fn replace_inner(&self, next: SessionInner) -> bool {
        self.replace_inner_keeping(next, |_, _| false, |_| true)
    }

    pub(super) fn replace_inner_keeping(
        &self,
        mut next: SessionInner,
        keep_owner: impl Fn(&str, &ProviderTool) -> bool,
        keep_ack: impl Fn(&ProviderTool) -> bool,
    ) -> bool {
        let mut inner = self.write_inner();
        let changed = inner.surface_mode != next.surface_mode || inner.tools != next.tools;

        // A catalog update can replace a binding before we hear its route close.
        // Keep only the identity so a stale tool list can't call the old route.
        let displaced = |name, owner: &ProviderTool| {
            !matches!(next.bindings.get(name), Some(ToolBinding::Forward(current)) if owner.matches(current))
                && keep_owner(name, owner)
        };
        for (name, owner) in &inner.displaced {
            if displaced(name.as_str(), owner) {
                next.displaced.insert(name.clone(), owner.clone());
            }
        }
        for (name, binding) in &inner.bindings {
            // If another provider claimed the name while its original module
            // was away, don't remember the substitute when the original returns.
            if inner.displaced.contains_key(name) {
                continue;
            }
            if let ToolBinding::Forward(forward) = binding {
                if matches!(next.bindings.get(name), Some(ToolBinding::Forward(current))
                    if forward.module_id == current.module_id && forward.bare_tool_name == current.bare_tool_name)
                {
                    continue;
                }
                let owner = ProviderTool::of(forward);
                if keep_owner(name, &owner) {
                    next.displaced.entry(name.clone()).or_insert(owner);
                }
            }
        }

        // Old tool lists can still use an inert acknowledgement. Retain the
        // ack-only binding without advertising it or keeping a provider route,
        // unless its provider now marks the tool as a duplicate of the host's.
        for (name, binding) in &inner.bindings {
            if matches!(binding, ToolBinding::AckOnly { owner, .. } if keep_ack(owner))
                && !next.bindings.contains_key(name)
            {
                next.bindings.insert(name.clone(), binding.clone());
            }
        }

        *inner = next;
        changed
    }
}
