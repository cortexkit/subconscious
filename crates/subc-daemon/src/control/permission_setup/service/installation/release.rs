use cortexkit_release_index::ReleaseIndex;
use subc_control::PermissionSetupProgram;

use crate::program_origin::unstamped::{match_generation, GenerationMatch};

pub(super) fn joint_match(
    index: &ReleaseIndex,
    target: &str,
    main_sha256: &str,
    program: PermissionSetupProgram,
    program_sha256: &str,
) -> GenerationMatch {
    let main = PermissionSetupProgram::Cerebellum.as_str();
    let matched = match match_generation(index, target, main, |digest| digest == main_sha256) {
        GenerationMatch::One(matched) => matched,
        other => return other,
    };
    // Both digests must come from the same component of this exact signed
    // generation. A helper's separate match, even at the same version, proves nothing.
    let target_assets = &index.components[&matched.component].assets[target];
    if target_assets
        .get(program.as_str())
        .and_then(|asset| asset.executable_sha256.as_deref())
        == Some(program_sha256)
    {
        GenerationMatch::One(matched)
    } else {
        GenerationMatch::None
    }
}

#[cfg(target_os = "macos")]
pub(super) fn proofs(
    main_sha256: &str,
    programs: &[(PermissionSetupProgram, String)],
) -> std::collections::HashMap<PermissionSetupProgram, [u8; 32]> {
    use crate::program_origin::unstamped;
    use cortexkit_release_index::current_target;

    let Some((root, target)) = unstamped::release_index_root().zip(current_target()) else {
        return std::collections::HashMap::new();
    };
    proofs_at(&root, target, main_sha256, programs)
}

fn proofs_at(
    root: &std::path::Path,
    target: &str,
    main_sha256: &str,
    programs: &[(PermissionSetupProgram, String)],
) -> std::collections::HashMap<PermissionSetupProgram, [u8; 32]> {
    use crate::program_origin::unstamped::{self, current_admits, ReleaseMatch};
    use crate::release_trust;
    use cortexkit_release_index::kept;

    let mut verified = std::collections::HashMap::new();
    let Ok(current) = unstamped::read_current(root).1 else {
        return verified;
    };
    let mut history: Vec<_> = programs
        .iter()
        .filter_map(|(program, digest)| {
            match joint_match(&current.index, target, main_sha256, *program, digest) {
                GenerationMatch::One(matched) if current_admits(&current.index, &matched) => {
                    verified.insert(
                        *program,
                        kept::pair_digest(&current.bytes, current.signature.as_bytes()),
                    );
                    None
                }
                GenerationMatch::None => {
                    Some((*program, digest, None::<(ReleaseMatch, [u8; 32])>, false))
                }
                _ => None,
            }
        })
        .collect();
    if !history.is_empty() {
        let keys = release_trust::keys_for_kept(root);
        let mut generations = kept::generation_names(root).unwrap_or_default();
        generations.sort_unstable();
        for generation in generations
            .into_iter()
            .filter(|name| *name != current.generation)
        {
            let Ok(pair) = kept::read_generation_with_next(root, &generation) else {
                continue;
            };
            let Ok(index) = release_trust::verify_kept(&pair, &keys) else {
                continue;
            };
            for (program, digest, matched, rejected) in &mut history {
                match joint_match(&index, target, main_sha256, *program, digest) {
                    GenerationMatch::One(candidate) => match matched {
                        Some((previous, _)) => *rejected |= previous != &candidate,
                        None => {
                            *matched = Some((
                                candidate,
                                kept::pair_digest(
                                    &pair.primary.bytes,
                                    pair.primary.signature.as_bytes(),
                                ),
                            ))
                        }
                    },
                    GenerationMatch::Rejected => *rejected = true,
                    GenerationMatch::None => (),
                }
            }
        }
        verified.extend(
            history
                .into_iter()
                .filter_map(|(program, _, matched, rejected)| {
                    let (matched, proof) = matched?;
                    (!rejected && current_admits(&current.index, &matched))
                        .then_some((program, proof))
                }),
        );
    }
    // Do not publish evidence checked against a floor that was replaced while
    // the historical generations were being read.
    if kept::current_generation(root).ok() != Some(current.generation) {
        verified.clear();
    }
    verified
}

#[cfg(all(test, feature = "test-support"))]
mod tests {
    use super::*;
    use crate::program_origin::unstamped::tests::{
        component, publish, release_test_sandbox, write_generation,
    };
    use cortexkit_release_index::current_target;
    use serde_json::json;
    use PermissionSetupProgram::{Cerebellum, CerebellumFda};

    #[test]
    fn release_requires_admitted_joint_proof_in_one_signed_generation() {
        let Some(root) = release_test_sandbox(concat!(
            module_path!(),
            "::release_requires_admitted_joint_proof_in_one_signed_generation"
        )) else {
            return;
        };
        let target = current_target().unwrap();
        let main = "a".repeat(64);
        let helper = "b".repeat(64);
        let programs = [(Cerebellum, main.clone()), (CerebellumFda, helper.clone())];
        let main_component = component(json!("1.0.0"), Cerebellum.as_str(), &main);
        let helper_component = component(json!("1.0.0"), CerebellumFda.as_str(), &helper);
        write_generation(&root, &json!({"cerebellum": helper_component}), true);
        publish(&root, &json!({"cerebellum": main_component}), true);
        let read = || proofs_at(&root, target, &main, &programs);
        assert!(read().contains_key(&Cerebellum));
        assert!(!read().contains_key(&CerebellumFda));

        publish(
            &root,
            &json!({"cerebellum": main_component, "another": helper_component}),
            true,
        );
        assert!(!read().contains_key(&CerebellumFda));

        let mut joint = main_component.clone();
        joint["assets"][target][CerebellumFda.as_str()] =
            helper_component["assets"][target][CerebellumFda.as_str()].clone();
        write_generation(&root, &json!({"cerebellum": joint}), false);
        assert!(!read().contains_key(&CerebellumFda));
        let (joint_generation, proof) =
            write_generation(&root, &json!({"cerebellum": joint}), true);
        assert_eq!(read().get(&CerebellumFda), Some(&proof));
        assert_eq!(read().get(&CerebellumFda), Some(&proof));

        let mut raised = component(json!("2.0.0"), Cerebellum.as_str(), &"c".repeat(64));
        raised["min_version"] = json!("2.0.0");
        publish(&root, &json!({"cerebellum": raised}), true);
        assert!(read().is_empty());

        publish(&root, &json!({"cerebellum": main_component}), true);
        std::fs::remove_dir_all(root.join(joint_generation)).unwrap();
        assert!(read().contains_key(&Cerebellum));
        assert!(!read().contains_key(&CerebellumFda));
    }
}
