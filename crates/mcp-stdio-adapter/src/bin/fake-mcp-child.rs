use std::{
    collections::BTreeMap,
    io::{self, BufRead, Write},
    net::TcpStream,
};

use serde_json::{json, Value};

fn main() {
    if let Ok(address) = std::env::var("FIXTURE_CONTROL") {
        return follow_the_test(&address);
    }
    let mode = std::env::var("FIXTURE_MODE").unwrap_or_else(|_| "normal".to_string());
    let generation = if mode == "early-exit-recovery" {
        let path = std::env::var("FIXTURE_GENERATION_PATH").unwrap();
        let generation = std::fs::read_to_string(&path)
            .unwrap()
            .trim()
            .parse::<u64>()
            .unwrap()
            + 1;
        std::fs::write(path, generation.to_string()).unwrap();
        generation
    } else {
        0
    };
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();

    #[cfg(unix)]
    let mut grandchild = None;
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Ok(path) = std::env::var("FIXTURE_EVENTS_PATH") {
            let mut events = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            // One write per line: `writeln!` on a File issues several small writes, so a test
            // reading the file while this child appends could see half a line.
            events.write_all(format!("{request}\n").as_bytes()).unwrap();
        }
        let method = request.get("method").and_then(Value::as_str);
        if method.is_none() {
            continue;
        }
        if method == Some("notifications/initialized") {
            continue;
        }
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        if method == Some("initialize") {
            if mode == "initialize-error" {
                write_frame(
                    &mut stdout,
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"invalid"}}),
                );
                continue;
            }
            write_frame(
                &mut stdout,
                json!({"jsonrpc":"2.0","id":id,"result":{"capabilities":{}}}),
            );
            continue;
        }
        if mode == "hang" || mode == "hang-calls" && method != Some("tools/list") {
            // Simulate a wedged child: the request is consumed from stdin but
            // no response frame is ever written, while the process stays alive
            // and keeps its pipes open.
            continue;
        }
        if mode == "early-exit" {
            return;
        }
        if mode == "early-exit-recovery" {
            if generation == 3 {
                // Keep this replacement alive past the production ten-second
                // early-exit window, then close without answering the call.
                std::thread::sleep(std::time::Duration::from_millis(10_100));
            }
            return;
        }
        if mode == "slow" {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        if mode == "oversized" {
            write_frame(
                &mut stdout,
                json!({"jsonrpc":"2.0","id":id,"result":{"bytes":"x".repeat(256)}}),
            );
            continue;
        }

        if mode == "same-id-ping" {
            write_frame(
                &mut stdout,
                json!({"jsonrpc":"2.0","id":id,"method":"ping"}),
            );
        }

        if mode == "catalog" {
            let frame = match catalog_answer(method, &request) {
                Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
                Err(error) => json!({"jsonrpc":"2.0","id":id,"error":error}),
            };
            write_frame(&mut stdout, frame);
            continue;
        }

        let environment: BTreeMap<_, _> = std::env::vars().collect();
        #[cfg(unix)]
        if mode == "tree" && grandchild.is_none() {
            let mut helper = std::process::Command::new("/bin/sh")
                .args(["-c", "trap '' TERM; echo ready; exec sleep 600"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let mut ready = String::new();
            io::BufReader::new(helper.stdout.take().unwrap())
                .read_line(&mut ready)
                .unwrap();
            assert_eq!(ready.trim(), "ready");
            write_frame(
                &mut stdout,
                json!({"jsonrpc":"2.0","id":id,"result":{"grandchild_pid":helper.id()}}),
            );
            grandchild = Some(helper);
            continue;
        }
        let result = match method {
            Some("tools/list") if mode == "paginated" => {
                if request.pointer("/params/cursor").and_then(Value::as_str) == Some("p2") {
                    json!({"tools": [{"name": "second"}]})
                } else {
                    json!({"tools": [{"name": "first"}], "nextCursor": "p2"})
                }
            }
            Some("tools/list") if mode == "annotated" => json!({"tools": [
                {"name": "find_issue", "annotations": {"readOnlyHint": true}},
                {"name": "list_issues", "annotations": {"readOnlyHint": true}},
                {"name": "delete_issue",
                 "annotations": {"readOnlyHint": false, "destructiveHint": true}},
            ]}),
            Some("tools/list") => json!({"tools": [{"name": "fixture"}]}),
            Some("tools/call") if request.pointer("/params/attempt").is_some() => {
                attempt(&request["params"]["attempt"])
            }
            Some("tools/call") => json!({
                "descriptors": open_descriptors(),
                "echo": request.get("params").cloned().unwrap_or(Value::Null),
                "environment": environment,
                "working_folder": std::env::current_dir().unwrap(),
                "pid": std::process::id(),
            }),
            _ => json!({"unexpected_method": method}),
        };
        write_frame(
            &mut stdout,
            json!({"jsonrpc":"2.0","id":id,"result":result}),
        );
        if mode == "answer-once" {
            return;
        }
    }
    #[cfg(unix)]
    if let Some(mut helper) = grandchild {
        let _ = helper.wait();
    }
}

/// Leaves every decision to a test that listens on `address`. The test gets
/// each line this child reads, and each line it sends back is an order:
/// `{"say": "<line>"}` or `{"exit": <code>}`.
fn follow_the_test(address: &str) {
    let mut test = TcpStream::connect(address).expect("the test listens");
    let server = std::env::var("FIXTURE_SERVER").unwrap_or_default();
    writeln!(test, "{}", json!({"server": server})).unwrap();
    let orders = io::BufReader::new(test.try_clone().unwrap());
    std::thread::spawn(move || {
        for order in orders.lines().map_while(Result::ok) {
            let order: Value = serde_json::from_str(&order).unwrap();
            if let Some(line) = order["say"].as_str() {
                let mut stdout = io::stdout().lock();
                let _ = writeln!(stdout, "{line}").and_then(|()| stdout.flush());
            } else {
                std::process::exit(order["exit"].as_i64().unwrap() as i32);
            }
        }
        std::process::exit(0);
    });
    let may_read: usize =
        std::env::var("FIXTURE_READ_LINES").map_or(usize::MAX, |lines| lines.parse().unwrap());
    for line in io::stdin().lock().lines().take(may_read) {
        let Ok(line) = line else { return };
        writeln!(test, "{line}").unwrap();
    }
    if may_read < usize::MAX {
        // Alive, with input it never reads.
        loop {
            std::thread::park();
        }
    }
}

/// Tries one operation a sandbox may refuse, and says how it went.
fn attempt(request: &Value) -> Value {
    let text = |name: &str| request[name].as_str().unwrap_or_default().to_string();
    let path = text("path");
    let result = match text("kind").as_str() {
        "read" => std::fs::read(&path).map(drop),
        "write" => std::fs::write(&path, "written by the server"),
        #[cfg(unix)]
        "connect_unix" => std::os::unix::net::UnixStream::connect(&path).map(drop),
        "connect_tcp" => std::net::TcpStream::connect(text("address")).map(drop),
        other => Err(io::Error::other(format!("unknown attempt {other}"))),
    };
    match result {
        Ok(()) => json!({"allowed": true}),
        Err(error) => json!({"allowed": false, "error": error.to_string()}),
    }
}

/// Descriptors above the standard streams that this process was started with.
fn open_descriptors() -> Vec<String> {
    let names: Vec<_> = std::fs::read_dir("/dev/fd")
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.parse::<i32>().is_ok_and(|number| number > 2))
        .collect();
    // The listing's own descriptor is closed by now.
    names
        .into_iter()
        .filter(|name| std::fs::symlink_metadata(format!("/dev/fd/{name}")).is_ok())
        .collect()
}

/// Answers like a small real MCP server, with nothing that varies between runs:
/// `tools/list` returns two pages joined by `nextCursor`, `tools/call` runs
/// `get_forecast`, and an unknown cursor or tool gets a JSON-RPC error as the MCP
/// specification prescribes.
fn catalog_answer(method: Option<&str>, request: &Value) -> Result<Value, Value> {
    match method {
        Some("tools/list") => match request.pointer("/params/cursor") {
            None => Ok(json!({
                "tools": [{
                    "name": "get_forecast",
                    "title": "Weather forecast",
                    "description": "Daily forecast for a city.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "city": {"type": "string", "description": "City name"},
                            "days": {"type": "integer", "minimum": 1, "maximum": 7},
                        },
                        "required": ["city"],
                    },
                }],
                "nextCursor": "page-2",
            })),
            Some(cursor) if cursor == "page-2" => Ok(json!({
                "tools": [{
                    "name": "list_alerts",
                    "description": "Active weather alerts for a region.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"region": {"type": "string"}},
                        "required": ["region"],
                    },
                }],
            })),
            Some(cursor) => Err(json!({
                "code": -32602,
                "message": "Invalid cursor",
                "data": {"cursor": cursor},
            })),
        },
        Some("tools/call") => {
            let name = request.pointer("/params/name").and_then(Value::as_str);
            if name != Some("get_forecast") {
                return Err(json!({
                    "code": -32602,
                    "message": format!("Unknown tool: {}", name.unwrap_or_default()),
                }));
            }
            let city = request
                .pointer("/params/arguments/city")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            Ok(json!({
                "content": [{"type": "text", "text": format!("{city}: sunny, high 24 C")}],
                "isError": false,
            }))
        }
        _ => Err(json!({"code": -32601, "message": "Method not found"})),
    }
}

fn write_frame(stdout: &mut impl Write, value: Value) {
    serde_json::to_writer(&mut *stdout, &value).expect("fixture response serializes");
    stdout
        .write_all(b"\n")
        .expect("fixture stdout is available");
    stdout.flush().expect("fixture stdout flushes");
}
