use super::*;
use serde_json::json;

fn setting(address: &str, direct: &[&str]) -> ProxySetting {
    ProxySetting::in_settings(&json!({"proxy":{"address":address, "direct":direct}})).unwrap()
}

#[test]
fn an_address_is_a_scheme_a_server_and_a_port() {
    for address in [
        "http://proxy.example:8080",
        "socks5://proxy.example:1080",
        "http://192.0.2.7:3128",
        "http://[2001:db8::1]:8080",
        "http://my_proxy:1",
    ] {
        assert_eq!(check_address(address), Ok(()), "{address}");
        assert_eq!(setting(address, &[]).address(), address);
    }
}

#[test]
fn an_address_with_a_name_or_password_is_refused_without_repeating_it() {
    for address in [
        "http://somebody:tr0ub4dor@proxy.example:8080",
        "http://somebody@proxy.example:8080",
        "http://:tr0ub4dor@proxy.example:8080",
        "http://@proxy.example:8080",
        "somebody:tr0ub4dor@proxy.example:8080",
    ] {
        let document = json!({"proxy":{"address":address}});
        let problem = problem_in(&document).unwrap();
        assert_eq!(problem.pointer(), "/proxy/address");
        assert!(
            problem.message.contains("name or password"),
            "{}",
            problem.message
        );
        assert!(!problem.message.contains("tr0ub4dor"));
        assert_eq!(ProxySetting::in_settings(&document), None);
    }
    // The text says what else such a value would be.
    assert!(check_address("http://somebody:tr0ub4dor").is_err());
    assert!(check_address("http://somebody%40tr0ub4dor:80").is_err());
}

#[test]
fn an_address_that_programs_would_read_differently_is_refused() {
    for (address, said) in [
        ("proxy.example:8080", "http:// or socks5://"),
        ("https://proxy.example:8080", "http:// or socks5://"),
        ("socks4://proxy.example:8080", "http:// or socks5://"),
        ("HTTP://proxy.example:8080", "http:// or socks5://"),
        ("http://proxy.example", "name the port"),
        ("http://2001:db8::1:8080", "name the port"),
        ("http://[2001:db8::1]", "name the port"),
        ("http://proxy.example:", "port from 1 to 65535"),
        ("http://proxy.example:0", "port from 1 to 65535"),
        ("http://proxy.example:+80", "port from 1 to 65535"),
        ("http://proxy.example:65536", "port from 1 to 65535"),
        ("http://proxy.example:8080/", "end after the port"),
        ("http://proxy.example:8080?a=b", "end after the port"),
        ("http://proxy.example:8080#a", "end after the port"),
        ("http://proxy.example :8080", "spaces or control"),
        (" http://proxy.example:8080", "spaces or control"),
        ("http://proxy.example:8080\n", "spaces or control"),
        ("http://proxy\u{7}.example:8080", "spaces or control"),
        ("http://:8080", "name the proxy's server"),
        ("http://proxy..example:8080", "name the proxy's server"),
        ("http://proxy,example:8080", "name the proxy's server"),
    ] {
        let message = check_address(address).unwrap_err();
        assert!(message.contains(said), "{address:?}: {message}");
    }
    let long = format!("http://{}:80", "a".repeat(254));
    assert!(check_address(&long).is_err());
}

#[test]
fn entries_that_go_direct_are_checked_one_by_one() {
    for entry in [
        "intranet",
        "intranet.example",
        ".example",
        "intranet.example:8443",
        ".example:443",
        "192.0.2.7",
        "192.0.2.7:80",
        "10.0.0.0/8",
        "2001:db8::1",
        "[2001:db8::1]:80",
        "2001:db8::/32",
    ] {
        assert_eq!(check_direct(entry), Ok(()), "{entry}");
    }
    assert!(check_direct("*")
        .unwrap_err()
        .contains("leave the whole proxy setting out"));
    for entry in [
        "",
        "a.example,b.example",
        "a.example b.example",
        "a.example\n",
        "a.example\u{0}",
        "*.example",
        "http://a.example",
        "10.0.0.0/33",
        "10.0.0.0/8:80",
        "a.example/8",
        "a.example:0",
        ".",
    ] {
        assert!(check_direct(entry).is_err(), "{entry:?}");
    }
    assert!(check_direct(&"a".repeat(254)).is_err());

    let problem = problem_in(&json!({"proxy":{"direct":["a.example", "*"]}})).unwrap();
    assert_eq!(problem.pointer(), "/proxy/direct/1");
    let many = |count: usize| json!({"proxy":{"direct":vec!["a.example"; count]}});
    assert_eq!(problem_in(&many(100)), None);
    assert_eq!(problem_in(&many(101)).unwrap().pointer(), "/proxy/direct");
}

#[test]
fn an_empty_or_missing_address_names_no_proxy() {
    for settings in [
        json!({}),
        json!({"proxy":{}}),
        json!({"proxy":{"address":"", "direct":["a.example"]}}),
    ] {
        assert_eq!(problem_in(&settings), None);
        assert_eq!(ProxySetting::in_settings(&settings), None);
    }
}

#[test]
fn what_always_goes_direct_comes_before_the_entries_of_the_setting() {
    let setting = setting(
        "http://proxy.example:8080",
        &["Intranet.example", ".corp.example:8443", "10.0.0.0/9"],
    );
    assert_eq!(
        setting.no_proxy(),
        "localhost,127.0.0.1,::1,.local,Intranet.example,.corp.example:8443,10.0.0.0/9"
    );
}

#[test]
fn the_file_is_read_without_the_service() {
    let folder = cortexkit_test_support::ScratchDir::new("proxy-setting");
    let path = folder.join("daemon.jsonc");
    assert_eq!(ProxySetting::in_file(&path), Ok(None));
    fs::write(
        &path,
        "{\n  // A comment.\n  \"proxy\": {\"address\": \"socks5://proxy.example:1080\"},\n}\n",
    )
    .unwrap();
    let setting = ProxySetting::in_file(&path).unwrap().unwrap();
    assert_eq!(setting.address(), "socks5://proxy.example:1080");
    fs::write(
        &path,
        r#"{"proxy": {"address": "http://somebody:tr0ub4dor@proxy.example:1"}}"#,
    )
    .unwrap();
    let error = ProxySetting::in_file(&path).unwrap_err().to_string();
    assert!(
        error.starts_with("/proxy/address must not have a name"),
        "{error}"
    );
    assert!(!error.contains("tr0ub4dor"));
    fs::write(&path, "{").unwrap();
    let error = ProxySetting::in_file(&path).unwrap_err();
    assert!(matches!(error, FileError::Unreadable(_)), "{error:?}");
}
