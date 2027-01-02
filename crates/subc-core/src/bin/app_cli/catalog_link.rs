use std::ffi::OsString;

use super::CkError;
use subc_control::AppShow;

const PREFIX: &str = "alfonso://catalog/";
const MAX_ADDRESS_BYTES: usize = 200;
const INVALID_LINK: i32 = 65;

/// Interpret exactly one OS argument, without URL normalization or decoding.
pub(super) fn parse(args: &[OsString]) -> Option<AppShow> {
    let [address] = args else { return None };
    let address = address.to_str()?;
    if address.len() > MAX_ADDRESS_BYTES {
        return None;
    }
    let name = address.strip_prefix(PREFIX)?;
    AppShow::catalog_package(name).ok()
}

pub(super) fn refuse() -> CkError {
    // ck has no persistent logger for ordinary commands. Write only the
    // fixed diagnostic to its diagnostic stream, not the untrusted argument.
    eprintln!("a link of another form");
    CkError::RenderedExit {
        exit_code: INVALID_LINK,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_link_opener_refuses_malformed_addresses() {
        for bad in [
            "",
            "--json",
            "--subc",
            "alfonso:",
            "alfonso:catalog/@scope/name",
            "alfonso:///catalog/@scope/name",
            "Alfonso://catalog/@scope/name",
            "https://catalog/@scope/name",
            "alfonso://Catalog/@scope/name",
            "alfonso://something/@scope/name",
            "alfonso://catalog:80/@scope/name",
            "alfonso://someone@catalog/@scope/name",
            "alfonso://catalog/@scope/name?query=1",
            "alfonso://catalog/@scope/name#fragment",
            "alfonso://catalog/@scope/name@latest",
            "alfonso://catalog/@scope%2Fname",
            "alfonso://catalog/%40scope/name",
            "alfonso://catalog/@scope/na%6de",
            "alfonso://catalog/@scope/../name",
            "alfonso://catalog/@scope/./name",
            "alfonso://catalog/@scope\\name",
            "alfonso://catalog/@scope/name/extra",
            "alfonso://catalog/@scope//name",
            "alfonso://catalog/@scope/name/",
            "alfonso://catalog/@scope/na me",
            "alfonso://catalog/@scope/na\"me",
            "alfonso://catalog/@scope/na'me",
            "alfonso://catalog/@scоpe/name",
            "alfonso://catalog/@scope/ｎame",
            "alfonso://catalog/@scope/Name",
            "alfonso://catalog/@-scope/name",
            "alfonso://catalog/@scope-/name",
            "alfonso://catalog/@scope/-name",
            "alfonso://catalog/@scope/name-",
            "alfonso://catalog/@scope/name\n",
            " alfonso://catalog/@scope/name",
        ] {
            assert!(parse(&[bad.into()]).is_none(), "accepted {bad:?}");
        }
        assert!(parse(&[format!("{PREFIX}@scope/{}", "n".repeat(201)).into()]).is_none());
        let boundary = format!(
            "{PREFIX}@a/{}",
            "n".repeat(MAX_ADDRESS_BYTES - PREFIX.len() - 3)
        );
        assert!(parse(&[boundary.clone().into()]).is_some());
        assert!(parse(&[format!("{boundary}n").into()]).is_none());
        let valid = "alfonso://catalog/@a-1/hello-world";
        for extra in ["--json", "--subc", "another", valid] {
            assert!(parse(&[valid.into(), extra.into()]).is_none());
            let args = super::super::super::parse_args(
                ["ck", "app", "open", "alfonso-desktop", valid, extra].map(OsString::from),
            )
            .unwrap();
            assert!(matches!(
                args.command,
                super::super::Command::App(super::super::Action::InvalidLink)
            ));
        }
        assert_eq!(
            parse(&[valid.into()]),
            Some(AppShow::catalog_package("@a-1/hello-world").unwrap())
        );
    }

    #[tokio::test]
    async fn catalog_link_opener_rejects_bad_input_without_contacting_the_service() {
        let args = [
            "ck",
            "--subc",
            "no-service-here",
            "app",
            "open",
            "alfonso-desktop",
            "alfonso://catalog/@scope/name?bad",
        ];
        let error = super::super::super::run(args.map(OsString::from))
            .await
            .unwrap_err();
        assert!(matches!(error, CkError::RenderedExit { exit_code: 65 }));
    }
}
