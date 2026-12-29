//! What of a project's settings file this version of a module can use.
//!
//! A repository carries one settings file for everybody who works in it, and
//! their computers have different versions of a module. A setting that one
//! version doesn't know must not cost that computer the rest of the file. So
//! the smallest piece that doesn't fit is left out, and what remains is
//! checked like any other file.
//!
//! What remains always equals the same file with the lines left out deleted by
//! hand, so nobody gains more by writing a wrong line than by writing none.
//! Compared with refusing the file, though, leaving out a limit could allow
//! more. Two rules prevent that where the schema shows it:
//!
//! - A setting marked `x-ck-fleet` takes either the value for all computers or
//!   this computer's, never a mix. If any part of the file's value for it
//!   doesn't fit, all of it is left out, so the value for all computers stays.
//! - An object that exists only because of this file goes as a whole when one
//!   of its limits (`x-ck-bound`) doesn't fit, and so do the objects around it
//!   that the file makes, up to an entry of a map. In an object that the layers
//!   below have too, their limit still counts.
//!
//! The schema can't say that two settings are only safe together, and a limit
//! that this version doesn't know can't be recognized as one. A project's file
//! therefore can't rely on a limit that an older version doesn't know.

use std::borrow::Cow;

use super::*;

/// Files name at most this many pieces that were left out. The rest is
/// counted, because anybody may have written the file.
pub const MOST_NAMED_MISFITS: usize = 512;

/// A longer key doesn't fit, and a longer path is only counted. Each value
/// inside an object repeats the object's keys in its path, so without a limit
/// a small file could need a lot of memory.
const LONGEST_KEY: usize = 1024;

/// Why a piece of a project's file was left out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MisfitKind {
    /// The schema doesn't have the setting, or a part inside it.
    Unknown,
    /// The value has another type or shape, or isn't one of the allowed values.
    Invalid,
    /// The setting exists, but a project's file can't set it.
    NotAllowed,
    /// [`Schema::carrying`] says that this line isn't used, although it fits.
    Waiting,
}

/// One piece of a project's file that was left out.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Misfit {
    /// JSON pointer into the file.
    pub path: String,
    pub kind: MisfitKind,
    /// The mistake. Its path lies inside `path` when a part made the whole
    /// piece unusable.
    pub refusal: Refusal,
    /// The piece holds a limit that now doesn't count.
    pub limit: bool,
    /// The value for all computers stays in force instead.
    pub keeps_fleet: bool,
}

/// A project's file without the pieces that don't fit.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ProjectFit {
    pub document: Value,
    pub left_out: Vec<Misfit>,
    /// Pieces left out beyond [`MOST_NAMED_MISFITS`], or with a very long path.
    pub unnamed: u64,
}

impl ProjectFit {
    pub fn is_complete(&self) -> bool {
        self.left_out.is_empty() && self.unnamed == 0
    }
}

impl Schema {
    /// Leave out what doesn't fit in `document`, a project's settings file.
    /// `lower` has the layers below it, in ascending order. `refused_here`
    /// says whether the caller takes the setting with this schema from no
    /// project's file, for a reason that isn't in `x-ck-layers`.
    ///
    /// The result still has to pass [`Schema::review_tuple`]: a required
    /// setting of the root, a bound, or rules between settings can refuse
    /// what remains. The refusal is an error when the file can't be used at
    /// all, or when a lower layer isn't valid.
    pub fn fit_project<'a>(
        &'a self,
        lower: &[LayerValue],
        document: &'a Value,
        context: &'a ValidationContext,
        refused_here: &'a dyn Fn(&Value) -> bool,
    ) -> Result<ProjectFit, AttributedRefusal> {
        self.fit_file(Layer::Project, None, lower, document, context, refused_here)
    }

    /// Leave out undeclared members of a user or workspace file. Unlike
    /// [`Schema::fit_project`], this preserves known
    /// values, even invalid ones, for the caller to validate with the other settings.
    pub fn fit_local_layer(
        &self,
        layer: Layer,
        lower: &[LayerValue],
        document: &Value,
        context: &ValidationContext,
    ) -> Result<ProjectFit, AttributedRefusal> {
        self.fit_local_file(layer, None, lower, document, context)
    }

    /// Like [`Schema::fit_local_layer`], with an identity for ignored lines
    /// that must not apply to other files of the same layer.
    pub fn fit_local_file(
        &self,
        layer: Layer,
        file: Option<&str>,
        lower: &[LayerValue],
        document: &Value,
        context: &ValidationContext,
    ) -> Result<ProjectFit, AttributedRefusal> {
        if !matches!(layer, Layer::User | Layer::Workspace) {
            return Err(AttributedRefusal {
                refusal: refusal(RefusalCode::LayerForbidden, "", context),
                layer: Some(layer),
            });
        }
        self.fit_file(layer, file, lower, document, context, &|_| false)
    }

    fn fit_file<'a>(
        &'a self,
        layer: Layer,
        file: Option<&str>,
        lower: &[LayerValue],
        document: &'a Value,
        context: &'a ValidationContext,
        refused_here: &'a dyn Fn(&Value) -> bool,
    ) -> Result<ProjectFit, AttributedRefusal> {
        let whole = |refusal| AttributedRefusal {
            refusal,
            layer: Some(layer),
        };
        // The file's own ignored lines are left out like any other piece, so
        // that the rules for objects around them apply.
        let ignored: BTreeSet<&str> = self
            .ignored
            .iter()
            // Legacy carried values already have update notes. Only lines
            // ignored in a specific local file get this approval note.
            .filter(|line| layer == Layer::Project || line.file.is_some())
            .filter(|line| line.file.as_deref().is_none_or(|id| Some(id) == file))
            .filter(|line| line.applies_to(layer, document).is_some())
            .map(|line| line.path.as_str())
            .collect();
        if ignored.contains("") {
            return Ok(ProjectFit {
                document: Value::Object(Map::new()),
                left_out: vec![Misfit {
                    path: String::new(),
                    kind: MisfitKind::Waiting,
                    refusal: refusal(RefusalCode::ValueInvalid, "", context),
                    limit: sets_limit(&self.normalized, document),
                    keeps_fleet: false,
                }],
                unnamed: 0,
            });
        }
        if !document.is_object() {
            let refusal = validate(&self.normalized, document, "", Some(layer), true, context)
                .err()
                .unwrap_or_else(|| refusal(RefusalCode::ValueInvalid, "", context));
            return Err(whole(refusal));
        }
        let lower = self.without_ignored_layers(lower);
        let fleet = lower
            .iter()
            .find(|input| layer == Layer::Project && input.layer == Layer::Fleet)
            .map(|fleet| {
                self.fleet_settings()
                    .into_iter()
                    .filter(|marked| {
                        fleet.value.pointer(marked).is_some()
                            && !lower.iter().any(|layer| {
                                layer.layer != Layer::Fleet
                                    && self.sets_within(&layer.value, marked)
                            })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut layers = lower;
        layers.push(LayerValue::new(layer, document.clone()));
        let one_unit = self.one_unit_layers(&layers);
        let below = self.merge_layers(&one_unit[..one_unit.len() - 1], context)?;
        let mut fitting = Fitting {
            layer,
            context,
            refused_here,
            user_credentials: below.user_credentials,
            fleet,
            ignored,
            path: Vec::new(),
            left_out: Vec::new(),
            unnamed: 0,
        };
        match fitting.fit(
            &self.normalized,
            document,
            Below {
                value: Some(&below.effective),
                made_here: false,
                in_map: false,
            },
        ) {
            Fitted::Kept { value, .. } => {
                // The same order whether or not a build of `serde_json` keeps
                // the one of the file.
                fitting.left_out.sort_by(|a, b| a.path.cmp(&b.path));
                Ok(ProjectFit {
                    document: value,
                    left_out: fitting.left_out,
                    unnamed: fitting.unnamed,
                })
            }
            Fitted::Gone { .. } => Err(whole(
                fitting
                    .left_out
                    .pop()
                    .map(|misfit| misfit.refusal)
                    .unwrap_or_else(|| refusal(RefusalCode::ValueInvalid, "", context)),
            )),
        }
    }
}

struct Fitting<'a> {
    layer: Layer,
    context: &'a ValidationContext,
    refused_here: &'a dyn Fn(&Value) -> bool,
    user_credentials: BTreeSet<Digest>,
    /// Marked settings whose value for all computers is in force without the
    /// project's file.
    fleet: BTreeSet<String>,
    ignored: BTreeSet<&'a str>,
    path: Vec<Cow<'a, str>>,
    left_out: Vec<Misfit>,
    unnamed: u64,
}

/// What the layers below the project's file have at the same place.
#[derive(Clone, Copy)]
struct Below<'v> {
    /// With the built-in values that start to apply with the object.
    value: Option<&'v Value>,
    /// The place exists only because of the project's file.
    made_here: bool,
    /// Inside an entry of a map. The strict check doesn't take the variant of
    /// a union there from the layers below.
    in_map: bool,
}

enum Fitted {
    Kept {
        value: Value,
        /// Something inside was left out that holds a limit, and no layer
        /// below has the object around it.
        lost_limit: bool,
    },
    Gone {
        lost_limit: bool,
    },
}

impl<'a> Fitting<'a> {
    fn project(&self) -> bool {
        self.layer == Layer::Project
    }

    fn pointer(&self) -> String {
        self.path
            .iter()
            .fold(String::new(), |path, key| pointer(&path, key))
    }

    fn recorded(&self) -> (usize, u64) {
        (self.left_out.len(), self.unnamed)
    }

    fn leave_out(&mut self, refusal: Refusal, limit: bool) -> Fitted {
        let kind = match (refusal.code, refusal.rule.as_deref()) {
            (RefusalCode::LayerForbidden | RefusalCode::CredentialShared, _) => {
                MisfitKind::NotAllowed
            }
            (_, Some(RefusalRule::Undeclared)) => MisfitKind::Unknown,
            _ => MisfitKind::Invalid,
        };
        self.name(kind, refusal, limit, false)
    }

    fn name(&mut self, kind: MisfitKind, refusal: Refusal, limit: bool, fleet: bool) -> Fitted {
        // The root always gets its row: it is the reason for refusing the file.
        let path = self.pointer();
        if !path.is_empty()
            && (self.left_out.len() >= MOST_NAMED_MISFITS
                || path.len() > LONGEST_KEY
                || refusal.path.len() > 2 * LONGEST_KEY)
        {
            self.unnamed += 1;
        } else {
            self.left_out.push(Misfit {
                path,
                kind,
                refusal,
                limit,
                keeps_fleet: fleet,
            });
        }
        Fitted::Gone { lost_limit: limit }
    }

    /// One row for the whole piece here instead of the ones for its parts.
    /// `cause` is a part of it; without a row for that part, `refusal` says
    /// what is wrong.
    fn leave_out_whole(
        &mut self,
        start: (usize, u64),
        cause: Option<&str>,
        refusal: impl FnOnce() -> Refusal,
        limit: bool,
        fleet: bool,
    ) -> Fitted {
        let found = self.left_out.drain(start.0..).find(|misfit| {
            cause.is_none_or(|cause| {
                misfit
                    .path
                    .strip_prefix(cause)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
        });
        self.unnamed = start.1;
        match found {
            Some(part) => self.name(part.kind, part.refusal, limit, fleet),
            None if fleet => self.name(MisfitKind::Invalid, refusal(), limit, true),
            None => self.leave_out(refusal(), limit),
        }
    }

    fn refused(&self, code: RefusalCode) -> Refusal {
        refusal(code, &self.pointer(), self.context)
    }

    fn fit(&mut self, s: &Value, value: &'a Value, below: Below) -> Fitted {
        let start = self.recorded();
        let fitted = self.fit_parts(s, value, below);
        if s["x-ck-fleet"] == true
            && self.recorded() != start
            && self.fleet.contains(&self.pointer())
        {
            let limit =
                self.left_out[start.0..].iter().any(|part| part.limit) || sets_limit(s, value);
            let invalid = self.refused(RefusalCode::ValueInvalid);
            self.leave_out_whole(start, None, || invalid, limit, true);
            // The limit for all computers counts here.
            return Fitted::Gone { lost_limit: false };
        }
        fitted
    }

    fn fit_parts(&mut self, s: &Value, value: &'a Value, below: Below) -> Fitted {
        if self.not_allowed(s) {
            return self.leave_out(
                self.refused(RefusalCode::LayerForbidden),
                sets_limit(s, value),
            );
        }
        if !self.project() && !is_opaque(s) && !credential(s) {
            if let Some(array) = value.as_array().filter(|_| s["items"].is_object()) {
                let mut values = Vec::with_capacity(array.len());
                for (index, item) in array.iter().enumerate() {
                    self.path.push(Cow::Owned(index.to_string()));
                    let fitted = self.fit(
                        &s["items"],
                        item,
                        Below {
                            value: None,
                            made_here: true,
                            in_map: true,
                        },
                    );
                    self.path.pop();
                    if let Fitted::Kept { value, .. } = fitted {
                        values.push(value);
                    }
                }
                return Self::kept(Value::Array(values));
            }
        }
        let Some(object) = value.as_object().filter(|object| {
            !is_reference(object)
                && (has_parts(s)
                    || (!self.project()
                        && !is_opaque(s)
                        && !credential(s)
                        && s["type"] == "object"))
        }) else {
            return self.fit_whole(s, value);
        };
        let start = self.recorded();
        let mut below = below;
        let mut node = s;
        if let Some(branches) = tagged_branches(s) {
            let key = discriminator(branches).expect("normalized discriminator");
            let chosen = object.get(&key);
            node = match (chosen, variant(s, value)) {
                (Some(chosen), Some(node)) => {
                    let before = below.value.and_then(|below| below.get(&key));
                    if before.is_some_and(|before| before != chosen) {
                        // Another variant replaces the value below as a whole,
                        // and no built-in values are added.
                        below.value = None;
                        below.made_here = true;
                    }
                    node
                }
                (None, _) => match below.value.and_then(|below| variant(s, below)) {
                    Some(_) if below.in_map => return self.fit_whole(s, value),
                    Some(node) => node,
                    None => return self.no_variant(s, value),
                },
                (Some(_), None) => return self.no_variant(s, value),
            };
            if self.not_allowed(node) {
                return self.leave_out(
                    self.refused(RefusalCode::LayerForbidden),
                    sets_limit(node, value),
                );
            }
        }
        // Adding a key to such an object only tightens, so the ones that fit
        // stay, whatever happens to the others.
        let only_limits = node.get("x-ck-absent").is_some();
        let mut kept = Map::new();
        let mut lost_limit = false;
        for (key, child) in object {
            self.path.push(Cow::Borrowed(key));
            let fitted = self.fit_member(node, key, child, below, only_limits);
            self.path.pop();
            match fitted {
                Fitted::Kept {
                    value,
                    lost_limit: lost,
                } => {
                    kept.insert(key.clone(), value);
                    lost_limit |= lost;
                }
                Fitted::Gone { lost_limit: lost } => lost_limit |= lost,
            }
        }
        if !self.project() {
            return Self::kept(Value::Object(kept));
        }
        lost_limit &= below.made_here;
        let root = self.path.is_empty();
        let missing = required_keys(node).find(|key| {
            !kept.contains_key(*key) && below.value.is_none_or(|below| below.get(*key).is_none())
        });
        if let Some(key) = missing {
            // The strict check names a required setting that the file never had.
            if !root || object.contains_key(key) {
                let place = pointer(&self.pointer(), key);
                let refusal = refusal(RefusalCode::ValueInvalid, &place, self.context)
                    .with_rule(RefusalRule::Required { key: key.into() });
                let limit = sets_limit(node, value);
                return self.leave_out_whole(start, Some(&place), || refusal, limit, false);
            }
        }
        if lost_limit && !only_limits {
            let limit = self.left_out[start.0..]
                .iter()
                .find(|part| part.limit)
                .map(|part| part.path.clone());
            let invalid = self.refused(RefusalCode::ValueInvalid);
            return self.leave_out_whole(start, limit.as_deref(), || invalid, true, false);
        }
        if kept.len() < object.len() {
            if kept.is_empty() && !root {
                // An empty object would count as a value of its own.
                return Fitted::Gone { lost_limit };
            }
            if is_reference(&kept) {
                let refusal = self
                    .refused(RefusalCode::ValueInvalid)
                    .with_rule(RefusalRule::Reference);
                return self.leave_out_whole(start, None, || refusal, lost_limit, false);
            }
        }
        Fitted::Kept {
            value: Value::Object(kept),
            lost_limit,
        }
    }

    fn fit_member(
        &mut self,
        node: &Value,
        key: &str,
        value: &'a Value,
        below: Below,
        only_limits: bool,
    ) -> Fitted {
        let schema = child_schema(node, key);
        let limit = (self.project() && only_limits)
            || schema.is_some_and(|schema| sets_limit(schema, value));
        if self.project() && key.len() > LONGEST_KEY {
            let refusal =
                self.refused(RefusalCode::ValueInvalid)
                    .with_rule(RefusalRule::MaxLength {
                        bound: LONGEST_KEY as u64,
                    });
            return self.leave_out(refusal, limit);
        }
        if key.contains("{env:") || key.contains("{file:") {
            if !self.project() {
                return Self::kept(value.clone());
            }
            let refusal = self
                .refused(RefusalCode::ValueInvalid)
                .with_rule(RefusalRule::Expansion);
            return self.leave_out(refusal, limit);
        }
        let Some(schema) = schema else {
            let refusal = self
                .refused(RefusalCode::ValueInvalid)
                .with_rule(RefusalRule::Undeclared);
            return self.leave_out(refusal, limit);
        };
        if !self.project() && self.ignored.contains(self.pointer().as_str()) {
            return self.name(
                MisfitKind::Waiting,
                self.refused(RefusalCode::ValueInvalid),
                limit,
                false,
            );
        }
        let existing = below.value.and_then(|below| below.get(key));
        // An object that no layer below has starts from built-in values, in
        // the same way as when layers are merged.
        let start = match existing {
            Some(existing) => Some(Cow::Borrowed(existing)),
            None if value.is_object() && !is_opaque(schema) && !credential(schema) => {
                defaults(schema)
                    .or_else(|| member_defaults(schema))
                    .map(Cow::Owned)
            }
            None => None,
        };
        let named = node
            .get("properties")
            .is_some_and(|named| named.get(key).is_some());
        let recorded = self.recorded();
        let mut fitted = self.fit(
            schema,
            value,
            Below {
                value: start.as_deref(),
                made_here: below.made_here || existing.is_none(),
                in_map: below.in_map || !named,
            },
        );
        if !self.ignored.is_empty() && self.ignored.contains(self.pointer().as_str()) {
            let invalid = self.refused(RefusalCode::ValueInvalid);
            fitted = if self.recorded() == recorded {
                self.name(MisfitKind::Waiting, invalid, limit, false)
            } else {
                self.leave_out_whole(recorded, None, || invalid, limit, false)
            };
        }
        match fitted {
            // The limits of a map's entry are about that entry, which is gone
            // with them. The other entries stand on their own.
            Fitted::Gone { .. } if !named && !only_limits && value.is_object() => {
                Fitted::Gone { lost_limit: false }
            }
            Fitted::Gone { lost_limit } => Fitted::Gone {
                lost_limit: lost_limit || (only_limits && limit),
            },
            kept => kept,
        }
    }

    /// Check a value that has no parts of its own: a list, a union without a
    /// usable variant, or anything that isn't an object.
    fn fit_whole(&mut self, s: &Value, value: &Value) -> Fitted {
        if !self.project() {
            return Self::kept(value.clone());
        }
        let path = self.pointer();
        let checked =
            validate(s, value, &path, Some(Layer::Project), true, self.context).and_then(|()| {
                if schema_contains_credential(s) {
                    check_credentials(s, value, &path, &self.user_credentials, self.context)
                } else {
                    Ok(())
                }
            });
        match checked {
            Ok(()) => Fitted::Kept {
                value: value.clone(),
                lost_limit: false,
            },
            Err(refusal) => self.leave_out(refusal, sets_limit(s, value)),
        }
    }

    fn no_variant(&mut self, s: &Value, value: &Value) -> Fitted {
        if !self.project() {
            return Self::kept(value.clone());
        }
        let refusal = self
            .refused(RefusalCode::ValueInvalid)
            .with_rule(RefusalRule::Variant);
        self.leave_out(refusal, sets_limit(s, value))
    }

    fn not_allowed(&self, s: &Value) -> bool {
        self.project()
            && (is_opaque(s)
                || s.get("x-ck-layers")
                    .and_then(Value::as_array)
                    .is_some_and(|layers| !layers.iter().any(|layer| layer == "project"))
                || (!self.path.is_empty() && (self.refused_here)(s)))
    }

    fn kept(value: Value) -> Fitted {
        Fitted::Kept {
            value,
            lost_limit: false,
        }
    }
}

/// `{"env": "NAME"}` and `{"file": "path"}`, which no settings file may use.
fn is_reference(object: &Map<String, Value>) -> bool {
    object.len() == 1
        && object
            .iter()
            .any(|(key, value)| (key == "env" || key == "file") && value.is_string())
}

/// Whether members of a value can be left out one by one.
fn has_parts(s: &Value) -> bool {
    !credential(s)
        && (s["type"] == "object" || tagged_branches(s).is_some())
        && ["const", "enum", "x-ck-options"]
            .iter()
            .all(|keyword| s.get(keyword).is_none())
}

fn required_keys(node: &Value) -> impl Iterator<Item = &str> {
    node.get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .chain(
            node.get("properties")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter(|(_, child)| child.get("x-ck-required") == Some(&Value::Bool(true)))
                .map(|(key, _)| key.as_str()),
        )
}

/// Whether `value` sets a limit: a setting with a bound, or a key of an object
/// where a missing key allows most.
fn sets_limit(s: &Value, value: &Value) -> bool {
    if s.get("x-ck-bound").is_some() {
        return true;
    }
    if is_opaque(s) || credential(s) {
        return false;
    }
    if let Some(branches) = tagged_branches(s) {
        return match variant(s, value) {
            Some(branch) => sets_limit(branch, value),
            None => branches.iter().any(|branch| sets_limit(branch, value)),
        };
    }
    match value {
        Value::Object(object) => {
            (s.get("x-ck-absent").is_some() && !object.is_empty())
                || object.iter().any(|(key, value)| {
                    child_schema(s, key).is_some_and(|child| sets_limit(child, value))
                })
        }
        Value::Array(array) => array.iter().any(|value| sets_limit(&s["items"], value)),
        _ => false,
    }
}

#[cfg(test)]
#[path = "project_fit_tests.rs"]
mod tests;
