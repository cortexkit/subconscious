use std::{collections::BTreeMap, fs, path::PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

pub(super) struct Suite {
    dir: PathBuf,
    update: bool,
    samples: BTreeMap<String, Vec<u8>>,
}

impl Suite {
    pub(super) fn new(mode: &str) -> Self {
        Self {
            dir: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../vectors/ck-doctor-stream-v1")
                .join(mode),
            update: std::env::var_os("UPDATE_GOLDEN").is_some_and(|value| value == "1"),
            samples: BTreeMap::new(),
        }
    }

    pub(super) fn stream(&mut self, name: &str, stdout: Vec<u8>, stdin: Vec<u8>, exit: i32) {
        let lines: Vec<_> = lf_records(&stdout).collect();
        assert_eq!(lines.first().unwrap()["type"], "start", "{name}");
        let end = lines.last().unwrap();
        assert_eq!(end["type"], "end", "{name}");
        assert_eq!(end["exit_code"], exit, "{name}");
        assert_eq!(lines.iter().filter(|line| line["type"] == "end").count(), 1);
        for (i, line) in lines.iter().enumerate() {
            assert_eq!(line["schema"], "ck.doctor.event/v1", "{name}");
            assert_eq!(line["seq"], i + 1, "{name}");
        }
        self.sample(name, stdout, exit);
        if !stdin.is_empty() {
            lf_records(&stdin).for_each(drop);
            self.add(format!("{name}.stdin.jsonl"), stdin);
        }
    }

    pub(super) fn sample(&mut self, name: &str, stdout: Vec<u8>, exit: i32) {
        self.add(format!("{name}.stdout.jsonl"), stdout);
        self.add(format!("{name}.exit"), format!("{exit}\n").into_bytes());
    }

    fn add(&mut self, filename: String, bytes: Vec<u8>) {
        assert!(self.samples.insert(filename, bytes).is_none());
    }

    pub(super) fn finish(self, checksum_only: &[&str]) {
        let mut manifest = BTreeMap::new();
        for (name, bytes) in &self.samples {
            self.check(name, bytes);
            manifest.insert(name.clone(), Sha256::digest(bytes));
        }
        for &name in checksum_only {
            let bytes = fs::read(self.dir.join(name)).unwrap();
            assert!(manifest
                .insert(name.into(), Sha256::digest(bytes))
                .is_none());
        }
        let sums: String = manifest
            .iter()
            .map(|(name, hash)| format!("{hash:x}  {name}\n"))
            .collect();
        self.check("SHA256SUMS", sums.as_bytes());
        for entry in fs::read_dir(&self.dir).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            assert!(
                matches!(name.as_str(), "README.md" | "SHA256SUMS") || manifest.contains_key(&name),
                "unexpected sample file {}",
                self.dir.join(name).display()
            );
        }
    }

    fn check(&self, name: &str, actual: &[u8]) {
        let path = self.dir.join(name);
        if self.update {
            if fs::read(&path).ok().as_deref() != Some(actual) {
                fs::write(&path, actual).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            }
        } else {
            let expected =
                fs::read(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            assert!(
                actual == expected,
                "{} bytes differ; to update intentional wire changes see the vector README",
                path.display()
            );
        }
    }
}

fn lf_records(bytes: &[u8]) -> impl Iterator<Item = Value> + '_ {
    assert_eq!(bytes.last(), Some(&b'\n'));
    assert!(!bytes.contains(&b'\r'));
    bytes[..bytes.len() - 1]
        .split(|&byte| byte == b'\n')
        .map(|line| serde_json::from_slice::<Value>(line).unwrap())
}

pub(super) fn confirmation(
    outcome: Option<subc_presence::Outcome>,
) -> super::presence::Confirmation {
    use std::{
        io,
        sync::{mpsc, Arc},
        time::Duration,
    };
    use subc_presence::{Outcome, Withdraw};

    if let Some(outcome) = outcome {
        return super::presence::wait(None::<io::Empty>, None, |_| outcome);
    }

    struct Stdin(mpsc::Receiver<()>);
    impl io::Read for Stdin {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            self.0.recv().map_err(io::Error::other)?;
            Ok(0)
        }
    }
    struct Prompt(mpsc::Sender<()>);
    impl Withdraw for Prompt {
        fn withdraw(&self) {
            self.0.send(()).unwrap();
        }
    }
    let (close, stdin) = mpsc::channel();
    let (withdraw, prompt) = mpsc::channel();
    super::presence::wait(Some(Stdin(stdin)), None, move |publish| {
        publish(Arc::new(Prompt(withdraw)));
        close.send(()).unwrap();
        prompt.recv_timeout(Duration::from_secs(5)).unwrap();
        Outcome::Declined
    })
}
