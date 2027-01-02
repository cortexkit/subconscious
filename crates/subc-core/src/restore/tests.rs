use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
};

use cortexkit_restore::{
    answer::HereNow,
    manifest::{How, RestoreMember},
    plan::PlanSettings,
    run::HereReply,
};
use serde_json::{json, Value};
use subc_control::restore::RestoreSourceReply;

use super::{
    backup::{self, Inventory, Route, Source},
    cli,
    plan::{self, Disk, Host, Installed, Release},
    Refusal,
};

const COMPUTER: &str = "11111111111111111111111111111111";
const ACCOUNT: &str = "01JTESTACCT00000000000000N";

#[test]
fn restore_causes_publish_typed_core_tasks() {
    let list = cortexkit_causes::CauseList::parse(super::CAUSE_LIST).unwrap();
    assert_eq!(list.owner, "ck");
    for (code, group) in [
        ("pair_phone", "sign_in"),
        ("remove_lost_computer", "sign_in"),
        ("new_recovery_key", "settings"),
        ("look_at_permissions", "permission"),
        ("download_models", "settings"),
        ("delete_last_backup", "settings"),
        ("interrupted", "other"),
        ("restore_interrupted", "other"),
    ] {
        assert!(list
            .causes
            .iter()
            .any(|cause| cause.code == code && cause.group.as_str() == group));
    }
}

#[test]
fn only_a_backup_without_a_known_computer_asks_to_remove_it_by_hand() {
    let codes = |module: &str, plan: &cortexkit_restore::plan::Plan| {
        super::drive::follow_up(module, plan)
            .iter()
            .map(|(code, _)| *code)
            .collect::<Vec<_>>()
    };
    let mut plan = cortexkit_restore::plan::Plan::default();
    assert_eq!(
        codes("callosum", &plan),
        ["pair_phone", "remove_lost_computer"]
    );
    assert!(codes("example", &plan).is_empty());
    plan.lost = Some(serde_json::from_value(json!({"machine_id":COMPUTER})).unwrap());
    assert_eq!(codes("callosum", &plan), ["pair_phone"]);
    plan.lost = None;
    plan.this_computer = true;
    assert!(codes("callosum", &plan).is_empty());
}

#[test]
fn restore_causes_keep_ck_ownership_when_the_error_names_a_part() {
    let rows = Refusal::new("data_on_other_disk", "Cannot move the data.")
        .in_module("example")
        .into_causes();
    assert_eq!(
        serde_json::to_value(rows).unwrap(),
        json!([{
            "module":"ck", "code":"data_on_other_disk", "group":"disk",
            "values":{"module":{"id":"example"}}
        }])
    );
}

#[test]
fn restore_causes_keep_a_module_refusal_unchanged() {
    let cause = json!({"module":"example-owner","code":"blocked","group":"permission","values":{"count":3}});
    let mut reply = HereReply::refused("blocked", BTreeMap::new());
    reply.extra.insert("causes".into(), json!([cause]));
    let refused = plan::loss(reply, "example").unwrap_err();
    assert_eq!(
        serde_json::to_value(refused.into_causes()).unwrap(),
        json!([cause])
    );
}

#[test]
fn restore_plan_stream_sample_binds_the_exact_plan_bytes() {
    #[derive(serde::Deserialize)]
    struct Event<'a> {
        plan_sha256: String,
        #[serde(borrow)]
        plan: &'a serde_json::value::RawValue,
    }
    let sample = include_str!("../../../../vectors/ck-restore-v1/plan.jsonl");
    let event: Event<'_> = serde_json::from_str(sample.lines().next().unwrap()).unwrap();
    let plan = cortexkit_restore::plan::Plan::from_slice(event.plan.get().as_bytes()).unwrap();
    assert_eq!(plan.canonical_bytes().unwrap(), event.plan.get().as_bytes());
    assert_eq!(plan.canonical_digest().unwrap(), event.plan_sha256);
    assert_eq!(plan.modules[0].extra["aside"], json!(["local-cache"]));
}

fn selection_json() -> Value {
    json!({
        "name":"Old name\nnot a terminal line", "device":"device-1", "account_device":"2".repeat(64),
        "this_computer":false,
        "newest": { "account_id":ACCOUNT, "manifest_id":"backup-1", "commit_hash":"3".repeat(64),
            "made_at_ms":1798286400000u64, "download_bytes":60 }
    })
}

fn inventory_json() -> Value {
    json!({"backup":{"account_id":ACCOUNT,"device":"device-1","manifest_id":"backup-1",
        "commit_hash":"3".repeat(64),"made_at_ms":1798286400000u64},
        "entries":[
            {"id":"cerebellum/store","module":"cerebellum","version":"1.0.0","download_bytes":35,"disk_bytes":40},
            {"id":"aft/store","module":"aft","version":"1.0.0","download_bytes":30,"disk_bytes":30},
            {"id":"aft/this-computer","module":"aft","download_bytes":10,"disk_bytes":10},
            {"id":"absent/store","module":"absent","download_bytes":10,"disk_bytes":10}
        ],"download_bytes":60,"disk_bytes":90,"more":false})
}

struct StandIn {
    replies: RefCell<VecDeque<(&'static str, Value, Value)>>,
}

impl StandIn {
    fn new(replies: impl IntoIterator<Item = (&'static str, Value, Value)>) -> Self {
        Self {
            replies: RefCell::new(replies.into_iter().collect()),
        }
    }
}

impl Route for StandIn {
    async fn call(&self, module: &str, body: Value) -> Result<Value, Refusal> {
        let (expected_module, expected_body, reply) = self
            .replies
            .borrow_mut()
            .pop_front()
            .expect("unexpected routed call");
        assert_eq!((module, body), (expected_module, expected_body));
        Ok(reply)
    }
}

#[tokio::test]
async fn restore_sources_do_not_publish_a_partial_list_or_guess_a_size() {
    let mut second = selection_json();
    second["device"] = "device-2".into();
    second["newest"]
        .as_object_mut()
        .unwrap()
        .remove("download_bytes");
    let stub = StandIn::new([
        (
            "engram",
            json!({"method":"engram.restore_sources", "params":{}}),
            json!({"computers":[selection_json()], "more":true, "next_cursor":"second"}),
        ),
        (
            "engram",
            json!({"method":"engram.restore_sources", "params":{"cursor":"second"}}),
            json!({"result":{"computers":[second], "more":false}}),
        ),
    ]);
    let list = backup::sources(&stub, None).await.unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[1].newest.download_bytes, None);
    assert_eq!(list[0].newest.download_bytes, Some(60));
    let invalid = StandIn::new([(
        "engram",
        json!({"method":"engram.restore_sources", "params":{}}),
        json!({"computers":[selection_json()], "more":true}),
    )]);
    assert_eq!(
        backup::sources(&invalid, None).await.unwrap_err().code,
        "backup_unreadable"
    );
}

#[tokio::test]
async fn restore_inventory_never_switches_a_stale_choice_to_the_newest_backup() {
    let mut second = inventory_json();
    second["backup"]["manifest_id"] = "backup-2".into();
    let mut first = inventory_json();
    first["more"] = true.into();
    first["next_cursor"] = "second".into();
    let request = json!({"method":"engram.restore_inventory", "params":{"device":"device-1", "manifest_id":"backup-1", "commit_hash":"3".repeat(64)}});
    let next = {
        let mut next = request.clone();
        next["params"]["cursor"] = "second".into();
        next
    };
    let stub = StandIn::new([("engram", request, first), ("engram", next, second)]);
    let source = serde_json::from_value(selection_json()).unwrap();
    assert_eq!(
        backup::inventory(&stub, &source, None)
            .await
            .unwrap_err()
            .code,
        "backup_changed"
    );
}

#[tokio::test]
async fn restore_keeps_the_backup_modules_wrong_account_refusal() {
    let stub = StandIn::new([(
        "engram",
        json!({"method":"engram.restore_sources", "params":{}}),
        json!({"error":{"code":"wrong_account"}}),
    )]);
    let refusal = backup::sources(&stub, None).await.unwrap_err();
    assert_eq!(refusal.code, "wrong_account");
    assert!(refusal.message.contains("different account"));
}

struct Computer {
    listed: bool,
    free: u64,
    data_disk: u64,
    queried: RefCell<Vec<String>>,
    since: RefCell<Vec<Option<u64>>>,
    called_settings: Cell<bool>,
}

impl Computer {
    fn new(free: u64) -> Self {
        Self {
            listed: true,
            free,
            data_disk: 1,
            queried: RefCell::default(),
            since: RefCell::default(),
            called_settings: Cell::new(false),
        }
    }
}

impl Host for Computer {
    fn is_listed(&self, _: &Installed, _: &Release) -> bool {
        self.listed
    }

    async fn here(
        &self,
        module: &str,
        _: &Installed,
        _: How,
        since_ms: Option<u64>,
    ) -> Result<HereReply, Refusal> {
        self.queried.borrow_mut().push(module.into());
        self.since.borrow_mut().push(since_ms);
        Ok(if module == "aft" {
            HereReply::rows(vec![HereNow::named(
                "fonsos",
                Some(1),
                vec!["fon_1".into()],
                Some(vec!["Juniper\x1b[2J".into()]),
            )
            .unwrap()])
        } else {
            HereReply::default()
        })
    }

    fn data_disk(&self, _: &Installed) -> Result<Disk, Refusal> {
        Ok(Disk {
            id: self.data_disk,
            label: "Data".into(),
            free_bytes: self.free,
        })
    }

    fn download_disk(&self) -> Result<Disk, Refusal> {
        Ok(Disk {
            id: 1,
            label: "Downloads".into(),
            free_bytes: self.free,
        })
    }

    fn settings(
        &self,
        _: &Inventory,
        declarations: &BTreeMap<&str, &RestoreMember>,
    ) -> Option<PlanSettings> {
        if let Some(declaration) = declarations.get("aft") {
            assert_eq!(declaration.keep_settings, ["/port"]);
        }
        self.called_settings.set(true);
        None
    }
}

fn installed(module: &str, declaration: Value) -> Installed {
    Installed {
        program: PathBuf::from(module),
        data: None,
        live: false,
        release: Some(Release {
            version: "1.0.0".into(),
            executable_sha256: None,
            declaration: Ok(Some(
                RestoreMember::from_value(&declaration, module).unwrap(),
            )),
            formats: BTreeMap::from([("example.db".into(), 14)]),
        }),
    }
}

fn programs() -> BTreeMap<String, Installed> {
    BTreeMap::from([
        (
            "aft".into(),
            installed(
                "aft",
                json!({"how":"command", "how_joined":"running", "after":["cerebellum"],
            "entries":{"aft/this-computer":"this_computer"}, "secrets":["example."], "keep_settings":["/port"]}),
            ),
        ),
        (
            "cerebellum".into(),
            installed("cerebellum", json!({"how":"copy"})),
        ),
    ])
}

#[tokio::test]
async fn restore_plan_orders_checks_and_accounts_for_each_disk() {
    let host = Computer::new(100);
    let (source, inventory) = inputs();
    let preview = plan::build(&host, COMPUTER, source, &inventory, &programs())
        .await
        .unwrap();
    let plan = &preview.plan;
    assert_eq!(&*host.queried.borrow(), &["cerebellum", "aft"]);
    // Another computer's backup takes the place of everything here, whenever it began.
    assert_eq!(&*host.since.borrow(), &[None, None]);
    assert_eq!(plan.modules[1].entries, ["aft/store"]);
    assert_eq!(
        plan.left_out
            .iter()
            .map(|error| error.code.as_str())
            .collect::<Vec<_>>(),
        ["not_installed", "this_computer_only"]
    );
    assert_eq!(
        plan.space
            .iter()
            .map(|row| row.needed_bytes)
            .collect::<Vec<_>>(),
        [100]
    );
    assert_eq!(plan.secrets["aft"], ["example."]);
    assert_eq!(plan.here.machine_id, COMPUTER);
    assert!(plan.settings.is_none());
    assert!(host.called_settings.get());
    let bytes = plan.canonical_bytes().unwrap();
    assert_eq!(
        cortexkit_restore::plan::Plan::from_slice(&bytes)
            .unwrap()
            .canonical_bytes()
            .unwrap(),
        bytes
    );
    let text = cli::plan_text(&preview, None, "");
    assert!(text.starts_with("Bring back the backup of Study from "));
    assert!(text.contains("Study is still in your account. Remove it before you start:"));
    assert!(text.contains("ck account devices remove 'Study'"));
    assert_eq!(
        plan.lost.as_ref().unwrap().account_device,
        Some("2".repeat(64))
    );
    assert!(text.contains(r"Juniper\x1b[2J"));
    assert!(!text.contains('\x1b'));
    if std::env::var_os("CK_RESTORE_SHOW_TEST_PLAN").is_some() {
        print!("{text}");
    }
}

fn inputs() -> (RestoreSourceReply, Inventory) {
    let inventory: Inventory = serde_json::from_value(inventory_json()).unwrap();
    (
        serde_json::from_value(json!({"op":"restore.source", "this_computer":false,
            "lost":{"machine_id":"old-machine", "account_device":"2".repeat(64), "name":"Study"},
            "joined":false}))
        .unwrap(),
        inventory,
    )
}

#[tokio::test]
async fn restore_plan_commits_aside_paths_to_the_confirmed_bytes() {
    let (source, inventory) = inputs();
    let mut installed = programs();
    installed.insert(
        "cerebellum".into(),
        self::installed(
            "cerebellum",
            json!({
                "how":"copy", "replaces":"entries", "aside":["local-cache","other-cache"]
            }),
        ),
    );
    let preview = plan::build(
        &Computer::new(100),
        COMPUTER,
        source,
        &inventory,
        &installed,
    )
    .await
    .unwrap();
    let bytes = preview.canonical_bytes().unwrap();
    let plan = cortexkit_restore::plan::Plan::from_slice(&bytes).unwrap();
    assert_eq!(
        plan.module("cerebellum").unwrap().extra["aside"],
        json!(["local-cache", "other-cache"])
    );
    assert!(!plan.module("aft").unwrap().extra.contains_key("aside"));
}

#[tokio::test]
async fn restore_preview_warns_only_for_a_vault_store_without_recovery() {
    const SENTENCE: &str = "This backup has no recovery key, so your saved sign-ins and keys can't be brought back, nor chats that ran on Model Runner. You sign in again afterwards. Everything else comes back.";
    let mut installed = programs();
    installed.insert(
        "claustrum".into(),
        self::installed("claustrum", json!({"how":"running"})),
    );
    for (vault_entries, warned) in [
        (&[][..], false),
        (&["claustrum/recovery"][..], false),
        (&["claustrum/store", "claustrum/recovery"][..], false),
        (&["claustrum/store"][..], true),
    ] {
        let (source, _) = inputs();
        let mut inventory = inventory_json();
        inventory["entries"].as_array_mut().unwrap().extend(vault_entries.iter().map(|id| {
            json!({"id":id, "module":"claustrum", "version":"1.0.0", "download_bytes":1, "disk_bytes":1})
        }));
        let inventory = serde_json::from_value(inventory).unwrap();
        let preview = plan::build(
            &Computer::new(1000),
            COMPUTER,
            source,
            &inventory,
            &installed,
        )
        .await
        .unwrap();
        let text = cli::plan_text(&preview, None, "");
        assert_eq!(text.matches(SENTENCE).count(), usize::from(warned));
        if warned {
            assert!(text.contains(&format!("  Credential Vault\n    {SENTENCE}")));
        }
        let plan: Value = serde_json::from_slice(&preview.canonical_bytes().unwrap()).unwrap();
        let warnings: Vec<_> = plan["modules"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row.get("warning").map(|warning| (&row["module"], warning)))
            .collect();
        if warned {
            assert_eq!(
                warnings,
                [(
                    &json!("claustrum"),
                    &json!({"code":"no_recovery_key", "sentence":SENTENCE})
                )]
            );
        } else {
            assert!(warnings.is_empty());
        }
    }
}

#[tokio::test]
async fn restore_preview_distinguishes_a_named_backup_without_an_account_device_from_an_unknown_source(
) {
    let (source, inventory) = inputs();
    let mut preview = plan::build(
        &Computer::new(100),
        COMPUTER,
        source,
        &inventory,
        &programs(),
    )
    .await
    .unwrap();
    preview.plan.lost = None;
    let named = cli::plan_text(&preview, None, "Sloe house");
    assert!(named.contains("Sloe house isn't in your account any more."));
    assert!(!named.contains("Nobody knows which computer"));
    let unknown = cli::plan_text(&preview, None, "");
    assert!(unknown.contains("Nobody knows which computer of your account this backup is from."));
}

#[tokio::test]
async fn restore_words_use_readable_sizes_and_singular_counts() {
    let (source, inventory) = inputs();
    let mut preview = plan::build(
        &Computer::new(100),
        COMPUTER,
        source,
        &inventory,
        &programs(),
    )
    .await
    .unwrap();
    for row in &mut preview.plan.modules {
        row.lost_here.clear();
    }
    preview.plan.modules[0].comes_back =
        serde_json::from_value(json!([{"what":"chats", "count":1}])).unwrap();
    preview.plan.modules[0].lost_here =
        serde_json::from_value(json!([{"what":"fonsos", "ids":["example"], "names":["Juniper"]}]))
            .unwrap();
    let mut second = preview.plan.modules[0].clone();
    second.module = "example".into();
    preview.plan.modules.push(second);
    let text = cli::plan_text(&preview, None, "");
    assert!(text.contains("    1 chat\n"), "{text}");
    assert_eq!(
        text.matches("This Fonso will be deleted:\n    Juniper\n")
            .count(),
        1,
        "two parts named the same Fonso: {text}"
    );
    let mut second = preview.plan.modules[0].clone();
    second.lost_here = serde_json::from_value(json!([{
        "what":"fonsos", "ids":["example", "example-2"], "names":["Juniper", "Fern"], "count":4
    }]))
    .unwrap();
    preview.plan.modules.push(second);
    let text = cli::plan_text(&preview, None, "");
    assert!(
        text.contains("These Fonsos will be deleted:\n    Juniper\n    Fern\n    and 2 more\n"),
        "{text}"
    );
    assert_eq!(text.matches("    Juniper\n").count(), 1, "{text}");
    preview.plan.modules.pop();
    preview.plan.this_computer = true;
    preview.plan.modules[1].lost_here =
        serde_json::from_value(json!([{"what":"chats", "count":2}])).unwrap();
    let text = cli::plan_text(&preview, None, "");
    assert!(!text.contains("will be deleted"), "{text}");
    assert!(
        text.contains(
            "  This Fonso may be newer than the backup. It goes back to how it was, or is deleted if the backup doesn't have it:\n    Juniper\n  2 chats may be newer than the backup. They go back to how they were, or are deleted if the backup doesn't have them.\n"
        ),
        "{text}"
    );
    let mut listed: Source = serde_json::from_value(selection_json()).unwrap();
    listed.newest.download_bytes = Some(120_000_000);
    let text = cli::list_text(&[listed]);
    assert!(text.contains(", 120 MB\n"), "{text}");
}

#[test]
fn the_list_tells_a_computer_that_was_removed_from_the_backup_apart() {
    let listed = |this: bool, removed: Option<bool>| {
        let mut value = selection_json();
        value["name"] = json!("Study");
        value["this_computer"] = json!(this);
        if let Some(removed) = removed {
            value["removed"] = json!(removed);
        }
        let source: Source = serde_json::from_value(value).unwrap();
        let written = serde_json::to_value(&source).unwrap();
        assert_eq!(written.get("removed").is_some(), removed == Some(true));
        cli::list_text(&[source])
    };
    for (this, removed, name) in [
        (false, None, "Study — "),
        (false, Some(false), "Study — "),
        (false, Some(true), "Study (removed from the backup) — "),
        (true, None, "Study (this computer) — "),
        (
            true,
            Some(true),
            "Study (this computer, removed from the backup) — ",
        ),
    ] {
        let text = listed(this, removed);
        assert!(text.contains(&format!("\n{name}")), "{text}");
    }
}

#[tokio::test]
async fn restore_plan_reports_the_disk_shortfall() {
    let (source, inventory) = inputs();
    let refusal = plan::build(
        &Computer::new(99),
        COMPUTER,
        source,
        &inventory,
        &programs(),
    )
    .await
    .unwrap_err();
    assert_eq!(refusal.code, "no_room");
    assert_eq!(refusal.values["free_bytes"], 99);
    assert_eq!(refusal.values["needed_bytes"], 100);
}

#[tokio::test]
async fn restore_every_copy_needs_its_own_room_and_old_data_needs_none() {
    let (source, mut inventory) = inputs();
    let mut programs = programs();
    programs.insert(
        "aft".into(),
        installed(
            "aft",
            json!({"how":"copy", "keep_settings":["/port"], "entries":{"aft/this-computer":"this_computer"}}),
        ),
    );
    inventory.download_bytes = Some(20);
    // Two copies of 40 and 30 bytes stay beside the download of 20.
    for (free, fits) in [(90, true), (89, false)] {
        let host = Computer::new(free);
        let built = plan::build(&host, COMPUTER, source.clone(), &inventory, &programs).await;
        match built {
            Ok(preview) => {
                assert!(fits);
                assert_eq!(preview.plan.space[0].needed_bytes, 90);
            }
            Err(refusal) => {
                assert!(!fits);
                assert_eq!(refusal.code, "no_room");
            }
        }
    }
}

#[tokio::test]
async fn restore_plan_excludes_data_that_cannot_be_renamed_to_undo() {
    let (source, inventory) = inputs();
    let mut host = Computer::new(1000);
    host.data_disk = 2;
    let preview = plan::build(&host, COMPUTER, source, &inventory, &programs())
        .await
        .unwrap();
    assert!(preview.plan.modules.is_empty());
    assert!(host.queried.borrow().is_empty());
    assert_eq!(
        preview
            .plan
            .left_out
            .iter()
            .filter(|row| row.code == "data_on_other_disk")
            .count(),
        2
    );
    assert!(cli::plan_text(&preview, None, "")
        .contains("keeps its data as it is because it uses another disk"));
}

#[tokio::test]
async fn restore_plan_refuses_unlisted_programs_and_newer_formats_before_querying_modules() {
    let (source, inventory) = inputs();
    let mut host = Computer::new(100);
    host.listed = false;
    let refusal = plan::build(&host, COMPUTER, source.clone(), &inventory, &programs())
        .await
        .unwrap_err();
    assert_eq!(refusal.values["modules"], json!(["aft", "cerebellum"]));
    assert!(host.queried.borrow().is_empty());
    host.listed = true;
    let mut inventory = inventory;
    inventory.entries[0].formats = Some(BTreeMap::from([("example.db".into(), 15)]));
    let refusal = plan::build(&host, COMPUTER, source, &inventory, &programs())
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "update_first");
    assert_eq!(refusal.values["modules"], json!(["cerebellum"]));
    assert!(host.queried.borrow().is_empty());
}

#[tokio::test]
async fn restore_plan_leaves_out_only_the_modules_in_a_cycle() {
    let (source, inventory) = inputs();
    let host = Computer::new(100);
    let mut programs = programs();
    programs.insert(
        "cerebellum".into(),
        installed("cerebellum", json!({"how":"copy", "after":["aft"]})),
    );
    programs.insert(
        "absent".into(),
        installed("absent", json!({"how":"running", "after":["cerebellum"]})),
    );
    let plan = plan::build(&host, COMPUTER, source, &inventory, &programs)
        .await
        .unwrap()
        .plan;
    assert_eq!(
        plan.modules
            .iter()
            .map(|row| row.module.as_str())
            .collect::<Vec<_>>(),
        ["absent"]
    );
    assert_eq!(
        plan.left_out
            .iter()
            .filter(|row| row.code == "restore_dependency_cycle")
            .count(),
        2
    );
}

#[tokio::test]
async fn restore_unknown_space_is_not_zero_or_a_false_refusal() {
    let (source, mut inventory) = inputs();
    inventory.entries[0].download_bytes = None;
    inventory.entries[0].disk_bytes = None;
    let preview = plan::build(
        &Computer::new(90),
        COMPUTER,
        source,
        &inventory,
        &programs(),
    )
    .await
    .unwrap();
    let wire: Value = serde_json::from_slice(&preview.canonical_bytes().unwrap()).unwrap();
    assert!(wire["modules"][0].get("bytes").is_none());
    assert_eq!(wire["modules"][1]["bytes"], 30);
    assert_eq!(wire["space"][0]["at_least"], true);
    assert_eq!(wire["space"][0]["needed_bytes"], 60);
    assert!(cli::plan_text(&preview, None, "").contains("doesn't know how much room"));
}

#[tokio::test]
async fn restore_unknown_space_of_several_parts_is_one_line() {
    let (source, inventory) = inputs();
    let mut preview = plan::build(
        &Computer::new(100),
        COMPUTER,
        source,
        &inventory,
        &programs(),
    )
    .await
    .unwrap();
    let mut shown = |modules: &[&str]| {
        preview.unknown = modules.iter().map(|id| (*id).to_owned()).collect();
        let text = cli::plan_text(&preview, None, "");
        let lines = text.lines().filter(|line| line.contains("how much room"));
        lines.map(str::to_owned).collect::<Vec<_>>()
    };
    assert_eq!(
        shown(&["wernicke", "cingulate", "occipital", "fusiform", "basal", "plexus", "aft", "broca"]),
        ["CortexKit doesn't know yet how much room these parts need: Agent Foundational Toolkit, Approvals and 6 more."]
    );
    assert_eq!(
        shown(&["occipital", "cingulate", "basal"]),
        ["CortexKit doesn't know yet how much room these parts need: Approvals, Automations and Chat Views."]
    );
    assert_eq!(
        shown(&["cingulate"]),
        ["CortexKit doesn't know how much room Approvals needs. If there isn't enough, that part stays as it is, and the others go on."]
    );
}

/// `ck restore` prints these descriptions to the person as they are. The ones that it
/// adds to the list of what is left to do tell the reader what to do.
#[test]
fn restore_speaks_of_parts_and_to_the_reader() {
    let about = |code: &str| {
        crate::causes::restore::DEFINITIONS
            .iter()
            .find(|row| row.code == code)
            .unwrap()
            .about
    };
    for row in crate::causes::restore::DEFINITIONS {
        assert!(!row.about.contains("module"), "{}", row.about);
    }
    assert_eq!(
        about("look_at_permissions"),
        "Look at the permissions on this computer, and give the ones again that you still want: open Permissions in Alfonso."
    );
    for code in [
        "pair_phone",
        "remove_lost_computer",
        "new_recovery_key",
        "look_at_permissions",
        "download_models",
        "delete_last_backup",
    ] {
        assert!(!about(code).contains("person"), "{}", about(code));
    }
}

#[test]
fn restore_plan_refuses_more_fonsos_than_the_person_can_check() {
    let reply: HereReply = serde_json::from_value(json!({"here_now":[{
        "what":"fonsos","count":201,"ids_sha256":"3".repeat(64),
        "ids":(0..200).map(|id| id.to_string()).collect::<Vec<_>>(), "names":vec!["Fonso";200]
    }]}))
    .unwrap();
    assert_eq!(
        plan::loss(reply, "aft").unwrap_err().code,
        "too_many_fonsos"
    );
    let refused = HereReply::refused(
        "spending_history_here",
        BTreeMap::from([("count".into(), json!(3))]),
    );
    let refusal = plan::loss(refused, "example").unwrap_err();
    assert_eq!(refusal.code, "spending_history_here");
    assert_eq!(refusal.values["count"], 3);
}

#[test]
fn a_refusal_reads_as_a_sentence() {
    use super::Refusal;
    let mut refusal = Refusal::new("no_room", "There isn't enough room.").in_module("astrocyte");
    refusal.values.insert("free_bytes".into(), json!(3_000_000));
    refusal
        .values
        .insert("needed_bytes".into(), json!(1_200_000_000));
    assert_eq!(
        refusal.to_string(),
        "There isn't enough room. (Spending Tracker) It needs 1.2 GB, and 3 MB are free."
    );
    let mut refusal = Refusal::new("update_first", "Update CortexKit first.");
    refusal
        .values
        .insert("modules".into(), json!(["cingulate", "my-own"]));
    assert_eq!(
        refusal.to_string(),
        "Update CortexKit first. Parts: Approvals, my-own."
    );
    let refusal = Refusal::from_module("here_unreadable", "A part refused.", "astrocyte");
    assert_eq!(
        refusal.to_string(),
        "A part refused. (Spending Tracker) Existing data that cannot safely be discarded could not be read."
    );
    let refusal = Refusal::from_module("its_own", "A part refused.", "astrocyte");
    assert_eq!(
        refusal.to_string(),
        "A part refused. (Spending Tracker) Reason: its_own."
    );
    let mut refusal = Refusal::from_module("records_here", "A part refused.", "astrocyte");
    refusal.message = "This computer has spending records already.".into();
    refusal.in_its_words = true;
    refusal.values.insert("count".into(), json!(3));
    assert_eq!(
        refusal.to_string(),
        "Spending Tracker: This computer has spending records already."
    );
}
