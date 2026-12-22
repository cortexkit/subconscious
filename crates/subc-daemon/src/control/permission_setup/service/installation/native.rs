use std::{
    collections::HashMap,
    fs::File,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};
use subc_control::{PermissionSetupProgram, PermissionSetupResolveReply};
use subc_os::{
    code_signature::{file_signature, FileSignature},
    open_regular_nofollow,
};
use subc_protocol::peer::CallerOrigin;

use super::super::SetupIssuer;
#[cfg(feature = "dev-placement")]
use super::development;
use super::{
    facts::{hex, Installation, Observation},
    release, signing, SetupRegistration,
};
use crate::supervise::{FileStamp, SetupMainImage};

pub(super) fn verify(
    registration: &SetupRegistration,
    programs: &[PermissionSetupProgram],
    epoch: u128,
) -> HashMap<PermissionSetupProgram, PermissionSetupResolveReply> {
    let Some(captured) = registration
        .record
        .setup_image()
        .filter(|_| !programs.is_empty())
    else {
        return HashMap::new();
    };
    let Some(authority) = registration
        .record
        .capture()
        .filter(|capture| capture.first_party)
    else {
        return HashMap::new();
    };
    let home = crate::daemon_config::default_data_home().join("cortexkit");
    let bin = home.join("bin");
    if !bin.is_absolute() {
        return HashMap::new();
    }
    let Some(team) = signing::daemon_team() else {
        return HashMap::new();
    };
    let main_program = PermissionSetupProgram::Cerebellum;
    let Some(main) = Image::verify(&bin, main_program, &team, Some(captured)) else {
        return HashMap::new();
    };
    verify_observed(
        &home,
        authority.origin,
        programs,
        &registration.issuer,
        epoch,
        main,
        |program| Image::verify(&bin, program, &team, None),
    )
}

fn verify_observed(
    _home: &Path,
    origin: CallerOrigin,
    programs: &[PermissionSetupProgram],
    issuer: &SetupIssuer,
    epoch: u128,
    main: Image,
    mut observe_helper: impl FnMut(PermissionSetupProgram) -> Option<Image>,
) -> HashMap<PermissionSetupProgram, PermissionSetupResolveReply> {
    let main_program = PermissionSetupProgram::Cerebellum;
    let helpers: HashMap<_, _> = programs
        .iter()
        .copied()
        .filter(|program| *program != main_program)
        .filter_map(|program| observe_helper(program).map(|facts| (program, facts)))
        .collect();
    let image_for = |program| {
        if program == main_program {
            Some(&main)
        } else {
            helpers.get(&program)
        }
    };
    let main_sha256 = hex(main.observed.sha256);
    let resolve = |proof_for: &dyn Fn(PermissionSetupProgram, &Image) -> Option<[u8; 32]>| {
        programs
            .iter()
            .copied()
            .filter_map(|program| {
                let image = image_for(program)?;
                if program != main_program && !image.unchanged() {
                    return None;
                }
                let facts = Installation {
                    main: main.observed,
                    executable: image.observed,
                    proof: proof_for(program, image)?,
                };
                facts
                    .resolve(epoch, issuer, program, image.path.clone())
                    .map(|reply| (program, reply))
            })
            .collect()
    };
    match origin {
        CallerOrigin::Release => {
            let candidates: Vec<_> = programs
                .iter()
                .copied()
                .filter_map(|program| Some((program, hex(image_for(program)?.observed.sha256))))
                .collect();
            let proofs = release::proofs(&main_sha256, &candidates);
            if !main.unchanged() {
                return HashMap::new();
            }
            resolve(&|program, _| proofs.get(&program).copied())
        }
        #[cfg(feature = "dev-placement")]
        CallerOrigin::Development => {
            let Some(placement) =
                development::Placement::read(_home, &main_sha256, !helpers.is_empty())
            else {
                return HashMap::new();
            };
            resolve(&|program, image| {
                main.unchanged().then_some(())?;
                placement.proof(program, &hex(image.observed.sha256))
            })
        }
        _ => HashMap::new(),
    }
}

struct Image {
    file: File,
    path: PathBuf,
    stamp: FileStamp,
    observed: Observation,
}

impl Image {
    fn verify(
        bin: &Path,
        program: PermissionSetupProgram,
        team: &str,
        captured: Option<SetupMainImage>,
    ) -> Option<Self> {
        Self::check(
            bin,
            program,
            captured,
            |file| {
                let mut hash = Sha256::new();
                let FileSignature::Signed(cdhashes) =
                    file_signature(file, |bytes| hash.update(bytes)).ok()?
                else {
                    return None;
                };
                let hashes: Vec<_> = cdhashes.into_iter().map(|hash| hash.0).collect();
                (!hashes.is_empty()).then(|| (hash.finalize().into(), hashes))
            },
            |path, hashes| signing::installed(path, program.as_str(), team, hashes),
        )
    }

    fn check(
        bin: &Path,
        program: PermissionSetupProgram,
        captured: Option<SetupMainImage>,
        digest: impl FnOnce(&File) -> Option<([u8; 32], Vec<[u8; 20]>)>,
        signature: impl FnOnce(&Path, &[[u8; 20]]) -> bool,
    ) -> Option<Self> {
        let path = bin.join(program.as_str());
        let file = open_regular_nofollow(&path).ok()?;
        let stamp = FileStamp::read(&file)?;
        if captured.is_some_and(|capture| capture.stamp != stamp) {
            return None;
        }
        let (sha256, hashes) = digest(&file)?;
        if captured.is_some_and(|capture| capture.sha256 != sha256) {
            return None;
        }
        let observed = Observation {
            identity: stamp.setup_identity()?,
            sha256,
        };
        let image = Self {
            file,
            path,
            stamp,
            observed,
        };
        (image.unchanged() && signature(&image.path, &hashes) && image.unchanged()).then_some(image)
    }

    fn unchanged(&self) -> bool {
        FileStamp::read(&self.file) == Some(self.stamp)
            && open_regular_nofollow(&self.path)
                .ok()
                .and_then(|file| FileStamp::read(&file))
                == Some(self.stamp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::Read,
        os::unix::fs::{symlink, PermissionsExt},
    };

    #[test]
    fn observed_main_requires_same_spawn_stamp_and_digest() {
        let root = cortexkit_test_support::ScratchDir::new("setup-image");
        let program = PermissionSetupProgram::Cerebellum;
        let path = root.join(program.as_str());
        let digest = |mut file: &File| {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).ok()?;
            Some((Sha256::digest(bytes).into(), vec![[1; 20]]))
        };
        let check = |capture| Image::check(root.path(), program, capture, digest, |_, _| true);
        assert!(check(None).is_none());
        fs::write(&path, b"fixture main").unwrap();
        let baseline = check(None).unwrap();
        let capture = SetupMainImage {
            stamp: baseline.stamp,
            sha256: baseline.observed.sha256,
        };
        assert!(check(Some(capture)).is_some());
        assert!(check(Some(SetupMainImage {
            sha256: [0; 32],
            ..capture
        }))
        .is_none());
        assert!(Image::check(root.path(), program, Some(capture), digest, |_, _| false).is_none());

        let changed = Image::check(root.path(), program, Some(capture), digest, |path, _| {
            // Change only mtime on the original inode, between verification observations.
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH)
                .unwrap();
            true
        });
        assert!(changed.is_none());
        let current = check(None).unwrap();
        assert_eq!(
            current.observed.identity.device,
            baseline.observed.identity.device
        );
        assert_eq!(
            current.observed.identity.inode,
            baseline.observed.identity.inode
        );
        assert_eq!(current.observed.sha256, baseline.observed.sha256);

        let replacement = root.join("replacement");
        fs::write(&replacement, b"fixture main").unwrap();
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o600)).unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(check(Some(SetupMainImage {
            stamp: current.stamp,
            sha256: current.observed.sha256
        }))
        .is_none());
        assert!(check(None).is_some());
        fs::rename(&path, &replacement).unwrap();
        symlink(&replacement, &path).unwrap();
        assert!(check(None).is_none());
    }

    #[cfg(feature = "dev-placement")]
    #[test]
    fn companion_reader_verifies_each_program_for_inventory_and_single_resolve() {
        use crate::ConnectionId;
        use subc_control::{
            PermissionSetupModule, PermissionSetupProgram::*, PermissionSetupTarget, RouteTargetPin,
        };

        let home = cortexkit_test_support::ScratchDir::new("setup-dev-images");
        let bin = home.join("bin");
        let records = home.join("run/dev-origin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&records).unwrap();
        let main_path = bin.join(Cerebellum.as_str());
        let fda_path = bin.join(CerebellumFda.as_str());
        let pim_path = bin.join(CerebellumPim.as_str());
        let fda_bytes = b"#!/bin/sh\nprintf launched > \"$0.launched\"\n";
        let pim_bytes = b"#!/bin/sh\nprintf launched > \"$0.launched\"\n# PIM\n";
        let main_bytes = b"fixture main";
        let write = |path: &Path, bytes: &[u8], mode| {
            fs::write(path, bytes).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        write(&main_path, main_bytes, 0o600);
        write(&fda_path, fda_bytes, 0o700);
        write(&pim_path, pim_bytes, 0o700);
        let commit = "1".repeat(40);
        let main_digest = hex(Sha256::digest(main_bytes));
        let main_record = serde_json::json!({"schema":1,"module_id":"cerebellum",
            "program_sha256":main_digest,"published_commit":commit});
        let companion_record = serde_json::json!({"schema":1,"program_sha256":main_digest,
        "published_commit":commit, "companions":{
            "ck-cerebellum-pim":hex(Sha256::digest(pim_bytes)),
            "ck-cerebellum-fda":hex(Sha256::digest(fda_bytes))
        }});
        let main_record_path = records.join("cerebellum.json");
        let companion_path = records.join("cerebellum.companions.json");
        write(&main_record_path, main_record.to_string().as_bytes(), 0o600);
        write(
            &companion_path,
            companion_record.to_string().as_bytes(),
            0o600,
        );

        let issuer = SetupIssuer {
            connection: ConnectionId::new(4),
            module: PermissionSetupModule::Cerebellum,
            target: PermissionSetupTarget::from(RouteTargetPin {
                incarnation: "fixture".into(),
                spawn: 7,
            }),
        };
        let check = |program: PermissionSetupProgram, captured, identity: &str| {
            Image::check(
                &bin,
                program,
                captured,
                |mut file| {
                    let mut bytes = Vec::new();
                    file.read_to_end(&mut bytes).ok()?;
                    Some((Sha256::digest(bytes).into(), vec![[1; 20]]))
                },
                |_, _| identity == program.as_str(),
            )
        };
        let capture_main = || {
            let image = check(Cerebellum, None, Cerebellum.as_str()).unwrap();
            SetupMainImage {
                stamp: image.stamp,
                sha256: image.observed.sha256,
            }
        };
        let verify = |programs: &[PermissionSetupProgram], capture, wrong_identity| {
            let main = check(Cerebellum, Some(capture), Cerebellum.as_str()).unwrap();
            verify_observed(
                home.path(),
                CallerOrigin::Development,
                programs,
                &issuer,
                1,
                main,
                |program| {
                    let identity = if Some(program) == wrong_identity {
                        "wrong.identity"
                    } else {
                        program.as_str()
                    };
                    check(program, None, identity)
                },
            )
        };
        let capture = capture_main();
        let all = [Cerebellum, CerebellumFda, CerebellumPim];
        let baseline = verify(&all, capture, None);
        assert_eq!(baseline.len(), 3);
        let fda_id = &baseline[&CerebellumFda].install_id;
        let assert_fda_only = |wrong_identity| {
            let inventory = verify(&all, capture, wrong_identity);
            assert!(!inventory.contains_key(&CerebellumPim));
            assert_eq!(
                inventory[&Cerebellum].install_id,
                baseline[&Cerebellum].install_id
            );
            assert_eq!(&inventory[&CerebellumFda].install_id, fda_id);
            assert_eq!(
                &verify(&[CerebellumFda], capture, wrong_identity)[&CerebellumFda].install_id,
                fda_id
            );
            assert!(verify(&[CerebellumPim], capture, wrong_identity).is_empty());
        };
        assert_eq!(
            &verify(&[CerebellumFda], capture, None)[&CerebellumFda].install_id,
            fda_id
        );
        assert_fda_only(Some(CerebellumPim));
        fs::remove_file(&pim_path).unwrap();
        assert_fda_only(None);
        write(&pim_path, fda_bytes, 0o700);
        assert_fda_only(None);

        let replacement = bin.join("replacement");
        write(&replacement, fda_bytes, 0o700);
        fs::rename(&replacement, &fda_path).unwrap();
        let replaced = verify(&[CerebellumFda], capture, None);
        assert_ne!(&replaced[&CerebellumFda].install_id, fda_id);
        assert_eq!(
            replaced[&CerebellumFda].sha256,
            baseline[&CerebellumFda].sha256
        );

        // A second placement with identical main bytes and revision leaves an unattested helper.
        fs::remove_file(&companion_path).unwrap();
        write(&replacement, main_bytes, 0o600);
        fs::rename(&replacement, &main_path).unwrap();
        write(&main_record_path, main_record.to_string().as_bytes(), 0o600);
        let second_capture = capture_main();
        let second = verify(&all, second_capture, None);
        assert_eq!(second.len(), 1);
        assert!(second.contains_key(&Cerebellum));
        assert!(verify(&[CerebellumFda], second_capture, None).is_empty());
        assert!(fda_path.is_file());
        for program in [CerebellumFda, CerebellumPim] {
            assert!(!bin.join(format!("{}.launched", program.as_str())).exists());
        }
    }
}
