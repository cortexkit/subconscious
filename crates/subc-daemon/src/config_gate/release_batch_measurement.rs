use super::*;

#[test]
#[ignore = "measures the publication of a burst of 25 release admissions"]
fn measure_25_staggered_release_admissions() {
    let computer = computer!(measure_25_staggered_release_admissions);
    let path = computer.rig.path.join("subc.jsonc");
    let mut document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    const PARTS: usize = 25;
    for i in 1..PARTS {
        document["modules"][format!("part-{i:02}")] = document["modules"]["a"].clone();
    }
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    let configured =
        crate::daemon_config::parse_with_activity(&std::fs::read_to_string(&path).unwrap(), &path)
            .unwrap()
            .0
            .modules;
    computer.keep(10, "1.0.0");
    computer.install("1.0.0");
    let owner = computer.rig.owner("release-batch-measurement");
    computer.rig.stamp(&owner);
    {
        let mut state = owner.lock().unwrap();
        for i in 1..100 {
            let body = state.store.body().unwrap();
            let mut entry = body.generations[&1].as_ref().clone();
            entry.kind = crate::config_store::CommitKind::Approved;
            entry.tuples = [crate::config_store::Tuple {
                module: configured[i % PARTS].module_id.clone(),
                project: None,
            }]
            .into();
            let approved = body.approved.clone();
            state
                .store
                .commit_generation(entry, approved.clone(), approved, i as u64)
                .unwrap();
        }
    }
    computer.keep(20, "1.1.0");
    computer.install("1.1.0");

    let before = body(&owner);
    let approved = GateSnapshot::from_store(&before.approved).unwrap();
    let start_bytes = std::fs::metadata(computer.rig.path.join("store/approved.json"))
        .unwrap()
        .len();
    let parts: Vec<_> = configured
        .iter()
        .map(|part| {
            let module = &part.module_id;
            let base = crate::config_gate::program::approved_base(&approved, module);
            let actual = crate::config_gate::program::capture(&part.module_spec(), &[])
                .unwrap()
                .inputs;
            (module, base, approved.programs(module), actual)
        })
        .collect();
    assert_eq!(parts.len(), PARTS);
    let started = std::time::Instant::now();
    std::thread::scope(|scope| {
        for (i, (module, base, approved, actual)) in parts.into_iter().enumerate() {
            let owner = &owner;
            scope.spawn(move || {
                let arrival = started + Duration::from_millis(i as u64 * 10);
                std::thread::sleep(arrival.saturating_duration_since(std::time::Instant::now()));
                assert!(owner
                    .admit_release(module, &base, &approved, &actual)
                    .unwrap()
                    .is_ok());
            });
        }
    });
    let elapsed = started.elapsed();
    let commits = body(&owner).last_generation - before.last_generation;
    println!("{PARTS} parts at 10 ms intervals, {start_bytes} starting bytes: {commits} commits in {} ms", elapsed.as_millis());
}
