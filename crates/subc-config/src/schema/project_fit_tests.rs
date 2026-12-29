use super::*;
use serde_json::json;
use std::time::{Duration, Instant};

fn leaf(kind: &str, default: Value) -> Value {
    json!({"type": kind, "default": default, "description": "A setting"})
}

fn optional(kind: &str) -> Value {
    json!({"type": kind, "x-ck-required": false, "description": "A setting"})
}

fn with(mut node: Value, key: &str, value: Value) -> Value {
    node[key] = value;
    node
}

fn limit(default: i64) -> Value {
    with(
        leaf("integer", json!(default)),
        "x-ck-bound",
        json!("lower_only"),
    )
}

fn object(properties: Value) -> Value {
    json!({"type": "object", "unevaluatedProperties": false, "description": "A group",
        "properties": properties})
}

fn map(entry: Value) -> Value {
    json!({"type": "object", "unevaluatedProperties": false, "description": "A map",
        "patternProperties": {"^[a-z]+$": entry}})
}

fn schema_of(properties: Value) -> Schema {
    Schema::new(json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object", "unevaluatedProperties": false,
        "x-ck-layers": ["user", "project"], "x-ck-apply": "live",
        "properties": properties
    }))
    .unwrap()
}

/// One of each shape that decides what the smallest piece is.
fn schema() -> Schema {
    let small = with(
        with(optional("integer"), "x-ck-bound", json!("lower_only")),
        "maximum",
        json!(9),
    );
    schema_of(json!({
        "theme": leaf("string", json!("light")),
        "limit": with(limit(10), "maximum", json!(100)),
        "deny": with(leaf("array", json!([])), "items", leaf("string", json!(""))),
        "mine": with(leaf("integer", json!(1)), "x-ck-layers", json!(["user"])),
        "net": with(object(json!({"limit": limit(7), "other": leaf("integer", json!(0))})),
            "x-ck-fleet", json!(true)),
        "group": object(json!({"allow": leaf("boolean", json!(false)), "max": limit(5),
            "note": leaf("string", json!(""))})),
        "pair": with(with(object(json!({"from": optional("string"), "to": optional("string")})),
            "required", json!(["from", "to"])), "x-ck-required", json!(false)),
        "servers": map(object(json!({
            "url": {"type": "string", "x-ck-required": true, "description": "Address"},
            "max": small, "note": optional("string"),
            "limits": with(with(map(small.clone()), "x-ck-absent", json!("loosest")),
                "x-ck-required", json!(false)),
        }))),
        "mode": {"x-ck-required": false, "description": "A mode", "oneOf": [
            with(object(json!({"kind": {"type": "string", "const": "local", "description": "Kind",
                "x-ck-required": true}, "level": leaf("integer", json!(1))})),
                "required", json!(["kind"])),
            with(object(json!({"kind": {"type": "string", "const": "remote", "description": "Kind",
                "x-ck-required": true}, "host": optional("string"), "max": small})),
                "required", json!(["kind", "host"])),
        ]},
    }))
}

fn context() -> ValidationContext {
    ValidationContext::new("demo", Some("p".into()))
}

fn fit_with(
    schema: &Schema,
    lower: &[LayerValue],
    document: Value,
) -> Result<ProjectFit, AttributedRefusal> {
    schema.fit_project(lower, &document, &context(), &|_| false)
}

fn user(value: Value) -> Vec<LayerValue> {
    vec![LayerValue::new(Layer::User, value)]
}

#[test]
fn fitting_a_user_file_does_not_hide_missing_required_members_or_wrong_values() {
    let schema = schema();
    for (document, path, code) in [
        (
            json!({"pair":{"from":"somewhere","future":true}}),
            "/pair/to",
            RefusalCode::ValueInvalid,
        ),
        (
            json!({"limit":101,"future":true}),
            "/limit",
            RefusalCode::ValueInvalid,
        ),
        (
            json!({"limit":"wrong","future":true}),
            "/limit",
            RefusalCode::ValueInvalid,
        ),
    ] {
        let fit = schema
            .fit_local_layer(Layer::User, &[], &document, &context())
            .unwrap();
        assert_eq!(fit.left_out.len(), 1);
        assert_eq!(fit.left_out[0].kind, MisfitKind::Unknown);
        let refusal = schema
            .review_tuple(&user(fit.document), &context())
            .unwrap_err();
        assert_eq!(refusal.path, path);
        assert_eq!(refusal.code, code);
    }
}

#[test]
fn fitting_a_user_file_counts_unnamed_members_without_including_their_values() {
    let schema = schema();
    let document = Value::Object(
        (0..MOST_NAMED_MISFITS + 3)
            .map(|index| (format!("unknown_{index:04}"), json!("private value")))
            .collect(),
    );
    let fit = schema
        .fit_local_layer(Layer::User, &[], &document, &context())
        .unwrap();
    assert_eq!(fit.left_out.len(), MOST_NAMED_MISFITS);
    assert_eq!(fit.unnamed, 3);
    assert_eq!(fit.document, json!({}));
    assert!(!format!("{fit:?}").contains("private value"));
}

/// The check that knows nothing about leaving out.
fn strict(
    schema: &Schema,
    lower: &[LayerValue],
    document: &Value,
) -> Result<ReviewedTuple, Refusal> {
    let mut layers = lower.to_vec();
    layers.push(LayerValue::new(Layer::Project, document.clone()));
    schema.review_tuple(&layers, &context())
}

/// Path, kind and whether a limit is lost, for each piece left out.
fn rows(fit: &ProjectFit) -> Vec<(&str, MisfitKind, bool)> {
    fit.left_out
        .iter()
        .map(|part| (part.path.as_str(), part.kind, part.limit))
        .collect()
}

use MisfitKind::{Invalid, NotAllowed, Unknown};

#[test]
fn only_the_unknown_setting_of_a_file_is_left_out() {
    let fit = fit_with(
        &schema(),
        &user(json!({})),
        json!({"theme": "dark", "later": 1}),
    )
    .unwrap();
    assert_eq!(fit.document, json!({"theme": "dark"}));
    assert_eq!(rows(&fit), [("/later", Unknown, false)]);
    assert_eq!(
        strict(&schema(), &user(json!({})), &fit.document)
            .unwrap()
            .effective["theme"],
        "dark"
    );
}

/// The same line in the person's own file refuses that file, as before.
#[test]
fn the_same_mistake_in_the_users_file_is_refused() {
    let error = fit_with(
        &schema(),
        &user(json!({"later": 1})),
        json!({"theme": "dark"}),
    );
    let error = error.unwrap_err();
    assert_eq!(error.layer, Some(Layer::User));
    assert_eq!(error.refusal.path, "/later");
}

#[test]
fn one_wrong_member_leaves_the_rest_of_its_object() {
    let document = json!({"group": {"allow": true, "note": 5, "max": 3}});
    let fit = fit_with(&schema(), &user(json!({})), document).unwrap();
    assert_eq!(fit.document, json!({"group": {"allow": true, "max": 3}}));
    assert_eq!(rows(&fit), [("/group/note", Invalid, false)]);
}

/// `url` is required, so an entry without a usable one goes as a whole. When
/// the user's own file already has the address, only the wrong line goes.
#[test]
fn an_object_that_needs_the_wrong_member_goes_as_a_whole() {
    let document = json!({"theme": "dark", "servers": {"one": {"url": 5, "note": "n"},
        "two": {"url": "x"}}});
    let fit = fit_with(&schema(), &user(json!({})), document.clone()).unwrap();
    assert_eq!(
        fit.document,
        json!({"theme": "dark", "servers": {"two": {"url": "x"}}})
    );
    assert_eq!(rows(&fit), [("/servers/one", Invalid, false)]);
    assert_eq!(fit.left_out[0].refusal.path, "/servers/one/url");

    let own = user(json!({"servers": {"one": {"url": "mine"}}}));
    let fit = fit_with(&schema(), &own, document).unwrap();
    assert_eq!(rows(&fit), [("/servers/one/url", Invalid, false)]);
}

#[test]
fn of_two_settings_that_need_each_other_neither_stays_alone() {
    let document = json!({"theme": "dark", "pair": {"from": "a", "to": 2}});
    let fit = fit_with(&schema(), &user(json!({})), document).unwrap();
    assert_eq!(fit.document, json!({"theme": "dark"}));
    assert_eq!(rows(&fit), [("/pair", Invalid, false)]);
}

/// A limit that doesn't fit is marked, and the user's own still counts.
#[test]
fn a_limit_that_is_left_out_is_marked() {
    let schema = schema();
    let own = user(json!({"limit": 8, "group": {"max": 4}}));
    let document = json!({"limit": "low", "group": {"allow": true, "max": "low"}});
    let fit = fit_with(&schema, &own, document).unwrap();
    assert_eq!(
        rows(&fit),
        [("/group/max", Invalid, true), ("/limit", Invalid, true)]
    );
    let effective = strict(&schema, &own, &fit.document).unwrap().effective;
    assert_eq!(effective["limit"], 8);
    assert_eq!(
        effective["group"],
        json!({"allow": true, "max": 4, "note": ""})
    );
}

/// Without a server below, nothing else limits it.
#[test]
fn an_object_made_by_the_file_goes_with_its_limit() {
    let schema = schema();
    for (document, path) in [
        (
            json!({"servers": {"one": {"url": "x", "max": 50}}}),
            "/servers/one",
        ),
        (
            json!({"servers": {"one": {"url": "x", "limits": {"a": "b"}}}}),
            "/servers/one",
        ),
        (
            json!({"mode": {"kind": "remote", "host": "x", "max": 50}}),
            "/mode",
        ),
    ] {
        let fit = fit_with(&schema, &user(json!({})), document.clone()).unwrap();
        assert_eq!(rows(&fit), [(path, Invalid, true)], "{document}");
        assert_eq!(fit.document, json!({}), "{document}");
    }
    // Another entry of the same map stands on its own.
    let document = json!({"servers": {"one": {"url": "x", "max": 50}, "two": {"url": "y"}}});
    let fit = fit_with(&schema, &user(json!({})), document).unwrap();
    assert_eq!(rows(&fit), [("/servers/one", Invalid, true)]);
    assert_eq!(fit.document, json!({"servers": {"two": {"url": "y"}}}));
    // With the same entry in the user's file, that file's limit counts.
    let own = user(json!({"servers": {"one": {"url": "mine", "max": 3}}}));
    let document = json!({"servers": {"one": {"url": "x", "max": 50}}});
    let fit = fit_with(&schema, &own, document).unwrap();
    assert_eq!(rows(&fit), [("/servers/one/max", Invalid, true)]);
    let effective = strict(&schema, &own, &fit.document).unwrap().effective;
    assert_eq!(effective["servers"]["one"], json!({"url": "x", "max": 3}));
    // Nothing says that a setting this version doesn't know is a limit.
    let document = json!({"servers": {"one": {"url": "x", "later": 5}}});
    let fit = fit_with(&schema, &user(json!({})), document).unwrap();
    assert_eq!(rows(&fit), [("/servers/one/later", Unknown, false)]);
}

/// The file's value and the one for all computers are never mixed, so a part
/// that doesn't fit takes the whole setting with it.
#[test]
fn the_value_for_all_computers_stays_when_a_part_doesnt_fit() {
    let schema = schema();
    let mut layers = vec![LayerValue::new(Layer::Fleet, json!({"net": {"limit": 2}}))];
    for document in [
        json!({"net": {"limit": "low", "other": 1}}),
        json!({"net": {"limit": "low"}}),
    ] {
        let fit = fit_with(&schema, &layers, document).unwrap();
        assert_eq!(rows(&fit), [("/net", Invalid, true)]);
        assert!(fit.left_out[0].keeps_fleet);
        assert_eq!(fit.document, json!({}));
        let effective = strict(&schema, &layers, &fit.document).unwrap().effective;
        assert_eq!(effective["net"]["limit"], 2);
    }
    // With a value of the user's own, the one for all computers isn't used.
    layers.push(LayerValue::new(Layer::User, json!({"net": {"limit": 1}})));
    let document = json!({"net": {"limit": "low", "other": 1}});
    let fit = fit_with(&schema, &layers, document).unwrap();
    assert_eq!(rows(&fit), [("/net/limit", Invalid, true)]);
    let effective = strict(&schema, &layers, &fit.document).unwrap().effective;
    assert_eq!(effective["net"], json!({"limit": 1, "other": 1}));
}

/// One entry less in a list can allow more, so a list is one value.
#[test]
fn a_list_with_a_wrong_entry_is_left_out_as_a_whole() {
    let document = json!({"theme": "dark", "deny": ["a", 5]});
    let fit = fit_with(&schema(), &user(json!({})), document).unwrap();
    assert_eq!(fit.document, json!({"theme": "dark"}));
    assert_eq!(rows(&fit), [("/deny", Invalid, false)]);
    assert_eq!(fit.left_out[0].refusal.path, "/deny/1");
}

#[test]
fn settings_a_project_may_not_set_are_left_out() {
    let document = json!({"theme": "dark", "mine": 5, "limit": 3});
    let fit = schema()
        .fit_project(&user(json!({})), &document, &context(), &|node| {
            node["default"] == 10
        })
        .unwrap();
    assert_eq!(fit.document, json!({"theme": "dark"}));
    assert_eq!(
        rows(&fit),
        [("/limit", NotAllowed, true), ("/mine", NotAllowed, false)]
    );
}

/// What remains is checked as a whole. A bound that the file loosens refuses
/// the file, as before, and so does a missing setting of the root.
#[test]
fn a_loosened_bound_and_a_missing_root_setting_refuse_the_file() {
    let document = json!({"limit": 50, "later": 1});
    let fit = fit_with(&schema(), &user(json!({})), document).unwrap();
    assert_eq!(rows(&fit), [("/later", Unknown, false)]);
    let refusal = strict(&schema(), &user(json!({})), &fit.document).unwrap_err();
    assert_eq!(refusal.code, RefusalCode::BoundViolated);

    let name = json!({"type": "string", "x-ck-required": true, "description": "Name"});
    let schema = schema_of(json!({"name": name, "theme": leaf("string", json!(""))}));
    let error = fit_with(
        &schema,
        &user(json!({})),
        json!({"name": 5, "theme": "dark"}),
    );
    let error = error.unwrap_err();
    assert_eq!(error.layer, Some(Layer::Project));
    assert_eq!(error.refusal.path, "/name");
    assert!(fit_with(&schema, &user(json!({})), json!([1])).is_err());
}

/// A line that the schema was told to ignore stays out like any other piece:
/// it doesn't leave an empty object behind, which would hide the value for all
/// computers.
#[test]
fn a_line_that_waits_for_an_approval_is_left_out_like_the_others() {
    let mut carried = CarriedSettings::default();
    for (path, value) in [("/net/limit", json!(1)), ("/theme", json!("dark"))] {
        carried
            .ignored
            .push(IgnoredSetting::exact(Layer::Project, path, &value).unwrap());
    }
    let schema = schema().carrying(&carried).unwrap();
    let layers = vec![LayerValue::new(Layer::Fleet, json!({"net": {"limit": 2}}))];
    let document = json!({"net": {"limit": 1}, "theme": "dark", "limit": 3});
    let fit = fit_with(&schema, &layers, document).unwrap();
    assert_eq!(fit.document, json!({"limit": 3}));
    assert_eq!(
        rows(&fit),
        [
            ("/net", MisfitKind::Waiting, true),
            ("/theme", MisfitKind::Waiting, false)
        ]
    );
    let document = json!({"theme": "blue"});
    assert!(fit_with(&schema, &layers, document).unwrap().is_complete());
}

struct Random(u64);

impl Random {
    fn below(&mut self, end: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % end
    }

    fn one_in(&mut self, count: u64) -> bool {
        self.below(count) == 0
    }

    /// A value of `kinds`, sometimes of the wrong type or too large.
    fn leaf(&mut self, right: Value) -> Value {
        match self.below(60) {
            0 => json!("text"),
            1 => json!(5000),
            2 => json!(null),
            3 => json!({"x": 1}),
            _ => right,
        }
    }

    fn members(&mut self, members: Vec<(&str, Value)>) -> Value {
        let mut object = Map::new();
        for (key, value) in members {
            if !self.one_in(3) {
                object.insert(key.into(), value);
            }
        }
        if self.one_in(25) {
            object.insert("later".into(), json!({"new": true}));
        }
        Value::Object(object)
    }

    fn file(&mut self, wrong: bool) -> Value {
        let mut leaf = |right: Value| if wrong { self.leaf(right) } else { right };
        let group = vec![
            ("allow", leaf(json!(true))),
            ("max", leaf(json!(3))),
            ("note", leaf(json!("n"))),
        ];
        let net = vec![("limit", leaf(json!(1))), ("other", leaf(json!(2)))];
        let pair = vec![("from", leaf(json!("a"))), ("to", leaf(json!("b")))];
        let limits = vec![("a", leaf(json!(2))), ("b", leaf(json!(3)))];
        let one = vec![
            ("url", leaf(json!("x"))),
            ("max", leaf(json!(2))),
            ("note", leaf(json!("n"))),
        ];
        let mode = vec![
            ("host", leaf(json!("h"))),
            ("max", leaf(json!(2))),
            ("level", leaf(json!(2))),
        ];
        let kind = leaf(json!("remote"));
        let flat = vec![
            ("theme", leaf(json!("dark"))),
            ("limit", leaf(json!(4))),
            ("deny", leaf(json!(["a"]))),
        ];
        let limits = self.members(limits);
        let mut one = self.members(one);
        if self.one_in(2) {
            one["limits"] = limits;
        }
        let two = self.members(vec![("url", json!("y"))]);
        let mut mode = self.members(mode);
        if !self.one_in(4) {
            mode["kind"] = kind;
        }
        let mut members = flat;
        members.push(("servers", self.members(vec![("one", one), ("two", two)])));
        members.push(("group", self.members(group)));
        members.push(("net", self.members(net)));
        members.push(("pair", self.members(pair)));
        members.push(("mode", mode));
        if self.one_in(12) {
            members.push(("mine", json!(3)));
        }
        self.members(members)
    }
}

/// Delete `path` like a person would, with every object that it empties.
fn delete(document: &mut Value, path: &str) {
    let mut path = path;
    while let Some((parent, key)) = path.rsplit_once('/') {
        let object = document
            .pointer_mut(parent)
            .and_then(Value::as_object_mut)
            .expect("a row names a line of the file");
        assert!(object.remove(key).is_some(), "{path}");
        if !object.is_empty() || parent.is_empty() {
            return;
        }
        path = parent;
    }
}

/// The result is what the strict check gives for the same file with the
/// left-out lines deleted. So a wrong line never gives a file more than the
/// author could have by not writing it.
#[test]
fn a_file_counts_like_the_same_file_without_the_lines_left_out() {
    let schema = schema();
    let mut random = Random(0x5eed_cafe_f00d);
    let (mut whole, mut refused, mut parts) = (0, 0, BTreeMap::new());
    for round in 0..6000 {
        let mut lower = Vec::new();
        if random.one_in(2) {
            lower.push(LayerValue::new(Layer::Fleet, json!({"net": {"limit": 3}})));
        }
        if random.one_in(2) {
            let mut own = random.file(false);
            own.as_object_mut().unwrap().remove("later");
            let own = LayerValue::new(Layer::User, own);
            let layers = [&lower[..], std::slice::from_ref(&own)].concat();
            if schema.review_tuple(&layers, &context()).is_ok() {
                lower.push(own);
            }
        }
        let file = random.file(true);
        let before = strict(&schema, &lower, &file);
        let Ok(fit) = fit_with(&schema, &lower, file.clone()) else {
            assert!(before.is_err(), "{round}: {file}");
            refused += 1;
            continue;
        };
        if before.is_ok() {
            assert!(fit.is_complete(), "{round}: {file}: {:?}", fit.left_out);
            assert_eq!(fit.document, file, "{round}");
            whole += 1;
            continue;
        }
        let mut deleted = file.clone();
        for part in &fit.left_out {
            delete(&mut deleted, &part.path);
        }
        assert_eq!(fit.document, deleted, "{round}: {file}: {:?}", fit.left_out);
        // Nothing more is left out of what remains, and only a bound or a
        // rule between layers can still refuse it.
        let again = fit_with(&schema, &lower, deleted.clone()).unwrap();
        assert!(again.is_complete(), "{round}: {file}: {:?}", again.left_out);
        let after = strict(&schema, &lower, &deleted);
        if let Err(refusal) = &after {
            assert!(
                refusal.code == RefusalCode::BoundViolated || refusal.path == "/mode/kind",
                "{round}: {file}: {refusal}"
            );
        }
        for part in &fit.left_out {
            *parts.entry(format!("{:?}", part.kind)).or_insert(0) += 1;
            // Each piece is a reason of its own to refuse the file.
            let mut readded = deleted.clone();
            let mut place = &mut readded;
            let keys: Vec<_> = part.path[1..].split('/').collect();
            for key in &keys {
                if !place[*key].is_object() {
                    place[*key] = json!({});
                }
                place = &mut place[*key];
            }
            *place = file.pointer(&part.path).unwrap().clone();
            assert!(
                strict(&schema, &lower, &readded).is_err(),
                "{round}: {file}: {part:?}"
            );
            // The value for all computers isn't lost through a wrong part.
            if part.keeps_fleet {
                if let Ok(after) = &after {
                    assert_eq!(after.effective["net"]["limit"], 3, "{round}: {file}");
                }
            }
        }
        // A server that the file adds has every limit that the file wants.
        if let Ok(after) = &after {
            let wanted = file.pointer("/servers/one/max");
            let own = schema.review_tuple(&lower, &context()).unwrap().effective;
            if let (Some(wanted), None, Some(one)) = (
                wanted,
                own.pointer("/servers/one"),
                after.effective.pointer("/servers/one"),
            ) {
                assert_eq!(&one["max"], wanted, "{round}: {file}");
            }
        }
    }
    assert!(whole > 500 && refused < 100, "{whole} {refused}");
    assert_eq!(parts.len(), 3, "{parts:?}");
    assert!(parts.values().all(|count| *count > 100), "{parts:?}");
}

fn timed(what: &str, schema: &Schema, file: &Value) -> (ProjectFit, Duration) {
    let started = Instant::now();
    let lower = user(json!({}));
    let fit = fit_with(schema, &lower, file.clone()).unwrap();
    let _ = strict(schema, &lower, &fit.document);
    let took = started.elapsed();
    println!("{what}: {took:?}");
    (fit, took)
}

/// 390 settings of which this version knows 75, in groups like a real file.
#[test]
fn a_long_file_with_many_unknown_settings_keeps_the_known_ones() {
    let mut groups = Map::new();
    let mut file = Map::new();
    for group in 0..15 {
        let known: Map<_, _> = (0..5)
            .map(|index| (format!("known_{index}"), leaf("integer", json!(0))))
            .collect();
        groups.insert(format!("group_{group}"), object(Value::Object(known)));
        let lines: Map<_, _> = (0..5)
            .map(|index| (format!("known_{index}"), json!(index)))
            .chain((0..21).map(|index| (format!("later_{index}"), json!({"on": true}))))
            .collect();
        file.insert(format!("group_{group}"), Value::Object(lines));
    }
    let schema = schema_of(Value::Object(groups));
    let (fit, took) = timed("390 settings", &schema, &Value::Object(file));
    assert_eq!(fit.left_out.len(), 315);
    assert!(fit.left_out.iter().all(|part| part.kind == Unknown));
    let known = fit.document.as_object().unwrap().values();
    assert_eq!(
        known
            .map(|group| group.as_object().unwrap().len())
            .sum::<usize>(),
        75
    );
    assert!(took < Duration::from_secs(1), "{took:?}");
}

/// Files of about one MiB, the most the service reads. Work that grows with
/// the square of the file would need minutes here.
#[test]
fn a_hostile_file_costs_no_more_than_reading_it() {
    let words = |count: usize| {
        (0..count).map(|mut index| {
            let mut word = String::new();
            loop {
                word.push((b'a' + (index % 26) as u8) as char);
                index /= 26;
                if index == 0 {
                    return word;
                }
            }
        })
    };
    let schema = schema_of(json!({
        "numbers": map(leaf("integer", json!(0))),
        "maps": map(map(leaf("integer", json!(0)))),
        "unique": with(with(leaf("array", json!([])), "items", leaf("integer", json!(0))),
            "uniqueItems", json!(true)),
        "servers": map(object(json!({
            "url": {"type": "string", "x-ck-required": true, "description": "Address"}}))),
    }));
    let numbers: Map<_, _> = words(100_000).map(|word| (word, json!(1))).collect();
    let wrong: Map<_, _> = words(100_000).map(|word| (word, json!(""))).collect();
    let servers: Map<_, _> = words(60_000)
        .map(|word| (word, json!({"url": 1})))
        .collect();
    let unique: Vec<_> = (0..150_000).collect();
    for (what, file, unused) in [
        ("unknown settings", Value::Object(numbers.clone()), 100_000),
        ("map entries", json!({"numbers": numbers.clone()}), 0),
        ("wrong map entries", json!({"numbers": wrong}), 100_000),
        (
            "objects without a member they need",
            json!({"servers": servers}),
            60_000,
        ),
        ("a list of different numbers", json!({"unique": unique}), 0),
        (
            "a key repeated in every path",
            json!({"maps": {"a".repeat(400_000): numbers}}),
            1,
        ),
    ] {
        let (fit, took) = timed(what, &schema, &file);
        assert_eq!(fit.left_out.len() + fit.unnamed as usize, unused, "{what}");
        // A debug build on a busy computer has needed 21 seconds for one of these.
        assert!(took < Duration::from_secs(90), "{what}: {took:?}");
    }
}
