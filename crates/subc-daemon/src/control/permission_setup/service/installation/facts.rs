use std::path::PathBuf;

use hmac::{Hmac, Mac};
use sha2::Sha256;
use subc_control::{
    PermissionSetupFileIdentity, PermissionSetupInstallId, PermissionSetupProgram,
    PermissionSetupResolveReply,
};

use super::super::SetupIssuer;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Observation {
    pub(super) identity: PermissionSetupFileIdentity,
    pub(super) sha256: [u8; 32],
}

pub(super) fn hex(bytes: impl AsRef<[u8]>) -> String {
    use std::fmt::Write;
    let bytes = bytes.as_ref();
    let mut hex = String::with_capacity(2 * bytes.len());
    for byte in bytes {
        write!(&mut hex, "{byte:02x}").expect("writing to String cannot fail");
    }
    hex
}

pub(super) struct Installation {
    pub(super) main: Observation,
    pub(super) executable: Observation,
    pub(super) proof: [u8; 32],
}

impl Installation {
    pub(super) fn resolve(
        self,
        epoch: u128,
        issuer: &SetupIssuer,
        program: PermissionSetupProgram,
        path: PathBuf,
    ) -> Option<PermissionSetupResolveReply> {
        let mut id = Hmac::<Sha256>::new_from_slice(&epoch.to_be_bytes()).ok()?;
        id.update(b"permission-setup-install/v1\0");
        for field in [
            issuer.module.as_str(),
            &issuer.target.incarnation,
            program.as_str(),
        ] {
            id.update(&(field.len() as u64).to_be_bytes());
            id.update(field.as_bytes());
        }
        id.update(&issuer.target.spawn.to_be_bytes());
        id.update(&issuer.connection.get().to_be_bytes());
        for observed in [self.main, self.executable] {
            let identity = observed.identity;
            id.update(&identity.device.to_be_bytes());
            id.update(&identity.inode.to_be_bytes());
            id.update(&identity.mtime_sec.to_be_bytes());
            id.update(&identity.mtime_nsec.to_be_bytes());
            // Without the change time: macOS moves it when the person picks the
            // app in a file window, which is what this setup asks for. The
            // content is in the id.
            id.update(&observed.sha256);
        }
        id.update(&self.proof);
        PermissionSetupResolveReply::new(
            PermissionSetupInstallId::new(hex(id.finalize().into_bytes())).ok()?,
            program,
            path,
            hex(self.executable.sha256),
            self.executable.identity,
        )
        .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ConnectionId;
    use subc_control::{PermissionSetupModule, PermissionSetupTarget, RouteTargetPin};

    /// The sample in `vectors/permission-setup-v1` is a reply as this service
    /// makes it.
    #[test]
    fn a_reply_for_a_program_in_an_app_matches_its_sample() {
        use sha2::Digest as _;

        let identity = PermissionSetupFileIdentity {
            device: 16_777_234,
            inode: 345,
            mtime_sec: 1_797_760_000,
            mtime_nsec: 123_456_789,
            ctime_sec: 1_797_760_000,
            ctime_nsec: 345_678_901,
        };
        let observed = |sha256| Observation { identity, sha256 };
        let app =
            "/Users/example/.local/share/cortexkit/apps/cerebellum/Browser and Computer Use.app";
        let program = PermissionSetupProgram::CerebellumFda;
        let reply = Installation {
            main: observed([1; 32]),
            executable: observed([2; 32]),
            proof: [3; 32],
        }
        .resolve(
            4,
            &SetupIssuer {
                connection: ConnectionId::new(4),
                module: PermissionSetupModule::Cerebellum,
                target: PermissionSetupTarget::from(RouteTargetPin {
                    incarnation: "d1".into(),
                    spawn: 7,
                }),
            },
            program,
            format!("{app}/Contents/MacOS/{}", program.as_str()).into(),
        )
        .unwrap();
        assert_eq!(reply.app_path(), Some(std::path::Path::new(app)));
        let text = serde_json::to_string_pretty(&reply).unwrap() + "\n";
        let sums = format!(
            "{}  resolve-reply-in-app.json\n",
            hex(Sha256::digest(&text))
        );
        let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../vectors/permission-setup-v1");
        for (name, text) in [("resolve-reply-in-app.json", &text), ("SHA256SUMS", &sums)] {
            let path = folder.join(name);
            if std::env::var_os("UPDATE_GOLDEN").is_some() {
                std::fs::write(&path, text).unwrap();
            }
            assert_eq!(
                &std::fs::read_to_string(path).unwrap_or_default(),
                text,
                "{name}; regenerate with UPDATE_GOLDEN=1"
            );
        }
    }

    #[test]
    fn install_id_binds_both_file_observations_and_proof() {
        let issuer = SetupIssuer {
            connection: ConnectionId::new(4),
            module: PermissionSetupModule::Cerebellum,
            target: PermissionSetupTarget::from(RouteTargetPin {
                incarnation: "fixture".into(),
                spawn: 7,
            }),
        };
        let fixture = PermissionSetupFileIdentity {
            device: 12,
            inode: 34,
            mtime_sec: -2,
            mtime_nsec: 0,
            ctime_sec: -4,
            ctime_nsec: 999_999_999,
        };
        let resolve = |main, executable, proof, epoch| {
            Installation {
                main: Observation {
                    identity: main,
                    sha256: [1; 32],
                },
                executable: Observation {
                    identity: executable,
                    sha256: [2; 32],
                },
                proof: [proof; 32],
            }
            .resolve(
                epoch,
                &issuer,
                PermissionSetupProgram::CerebellumFda,
                "/fixture/private/bin/ck-cerebellum-fda".into(),
            )
        };
        let baseline = resolve(fixture, fixture, 3, 10).unwrap();
        assert_eq!(
            baseline.install_id,
            resolve(fixture, fixture, 3, 10).unwrap().install_id
        );
        let touched = PermissionSetupFileIdentity {
            ctime_sec: -3,
            ctime_nsec: 0,
            ..fixture
        };
        assert_eq!(
            baseline.install_id,
            resolve(touched, touched, 3, 10).unwrap().install_id
        );
        for changed in [
            PermissionSetupFileIdentity {
                device: 13,
                ..fixture
            },
            PermissionSetupFileIdentity {
                inode: 35,
                ..fixture
            },
            PermissionSetupFileIdentity {
                mtime_sec: -3,
                ..fixture
            },
            PermissionSetupFileIdentity {
                mtime_nsec: 1,
                ..fixture
            },
        ] {
            assert_ne!(
                baseline.install_id,
                resolve(fixture, changed, 3, 10).unwrap().install_id
            );
            assert_ne!(
                baseline.install_id,
                resolve(changed, fixture, 3, 10).unwrap().install_id
            );
        }
        assert_ne!(
            baseline.install_id,
            resolve(fixture, fixture, 5, 10).unwrap().install_id
        );
        assert_ne!(
            baseline.install_id,
            resolve(fixture, fixture, 3, 11).unwrap().install_id
        );
        let body = serde_json::to_string(&baseline).unwrap();
        let round_trip: PermissionSetupResolveReply = serde_json::from_str(&body).unwrap();
        assert_eq!((round_trip.mtime_sec, round_trip.mtime_nsec), (-2, 0));
        assert_eq!(
            (round_trip.ctime_sec, round_trip.ctime_nsec),
            (-4, 999_999_999)
        );
        let too_large = PermissionSetupFileIdentity {
            ctime_nsec: 1_000_000_000,
            ..fixture
        };
        assert!(resolve(fixture, too_large, 3, 10).is_none());
        assert!(!format!("{round_trip:?}").contains("/fixture/private"));
    }
}
