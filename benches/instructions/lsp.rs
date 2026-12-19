//! Exercise the real server outside Callgrind, including completion of suppressed publishes.

use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::Receiver;
use lsp_server::{Connection, Message, Notification, Request, Response};
use serde_json::{json, Value};
use venue_reader::server::{
    instructions::{self, Completion, URI},
    main_loop, ServerExit,
};

const TIMEOUT: Duration = Duration::from_secs(120);

struct ExpectedDiagnostics {
    total: usize,
    published: Value,
}

fn diagnostics(text: &str) -> ExpectedDiagnostics {
    let findings = instructions::prepare_diagnostics("cold", text)();
    ExpectedDiagnostics {
        total: findings.total,
        published: serde_json::from_slice(&findings.encoded()).unwrap(),
    }
}

struct Client {
    connection: Connection,
    server: JoinHandle<ServerExit>,
    done: Receiver<Completion>,
    published: Value,
}

impl Client {
    fn open(route: &str, text: &str, expected: &ExpectedDiagnostics) -> Self {
        let (connection, server) = Connection::memory();
        let (sender, done) = crossbeam_channel::unbounded();
        let server = thread::spawn(move || {
            instructions::observe(sender);
            main_loop(server)
        });
        let mut client = Self {
            connection,
            server,
            done,
            published: Value::Null,
        };
        client.request("initialize", instructions::initialize(route));
        client.notify("initialized", json!({}));
        client.notify("textDocument/didOpen", instructions::open(text));
        client.check_diagnostics(1, expected);
        client
    }

    fn notify(&self, method: &str, params: Value) {
        let notification = Notification {
            method: method.into(),
            params,
        };
        self.connection.sender.send(notification.into()).unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let request = Request {
            id: 1.into(),
            method: method.into(),
            params,
        };
        self.connection.sender.send(request.into()).unwrap();
        let mut applied = None;
        loop {
            match self.connection.receiver.recv_timeout(TIMEOUT).unwrap() {
                Message::Response(response) => {
                    assert_eq!(response.id, 1.into());
                    let result = response.response_result.unwrap();
                    if method == "workspace/executeCommand" {
                        assert!(result.is_null());
                        return applied.expect("guarded command must request workspace/applyEdit");
                    }
                    return result;
                }
                Message::Request(request) => {
                    assert_eq!(method, "workspace/executeCommand");
                    assert_eq!(request.method, "workspace/applyEdit");
                    assert!(applied.replace(request.params).is_none());
                    let response = Response::new_ok(request.id, json!({"applied":true}));
                    self.connection.sender.send(response.into()).unwrap();
                }
                Message::Notification(note) => {
                    assert_ne!(note.method, "textDocument/publishDiagnostics")
                }
            }
        }
    }

    fn check_diagnostics(&mut self, version: i32, expected: &ExpectedDiagnostics) {
        let completed = self.done.recv_timeout(TIMEOUT).unwrap();
        assert_eq!(completed.uri.as_str(), URI);
        assert_eq!(completed.version, version);
        // Only one document is open. Each change waits for the previous walk.
        assert_eq!(completed.generation, version as u64);
        assert_eq!(completed.total, expected.total);
        for message in self.connection.receiver.try_iter() {
            let Message::Notification(mut note) = message else {
                panic!("unexpected LSP message")
            };
            if note.method == "textDocument/publishDiagnostics" {
                assert_eq!(note.params["uri"], URI);
                assert_eq!(note.params["version"], version);
                self.published = note.params["diagnostics"].take();
            }
        }
        assert!(
            self.published == expected.published,
            "different final findings at version {version}"
        );
    }

    fn fix(&mut self, route: &str, text: &str, expected: &str, version: i32) -> Value {
        let actions = self.request("textDocument/codeAction", instructions::request());
        let actions = actions.as_array().unwrap();
        if route != "resolve" && text == expected {
            assert!(actions.is_empty());
            return Value::Null;
        }
        let [action] = actions.as_slice() else {
            panic!("expected exactly one action")
        };
        assert_eq!(action["kind"], "source.fixAll");
        let answer = match route {
            "resolve" => {
                assert!(action.get("edit").is_none() && action.get("data").is_some());
                self.request("codeAction/resolve", action.clone())
            }
            "command" | "discovery" => {
                assert!(action.get("edit").is_none());
                assert_eq!(action["command"]["command"], "fix.repairDataLength");
                self.request("workspace/executeCommand", action["command"].clone())
            }
            "eager" => {
                assert!(action.get("command").is_none());
                action.clone()
            }
            _ => panic!("unknown route {route}"),
        };
        check_edit(&answer["edit"], text, expected, version);
        answer["edit"]["documentChanges"][0]["edits"][0].clone()
    }

    fn close(mut self) {
        self.request("shutdown", Value::Null);
        self.notify("exit", Value::Null);
        assert_eq!(self.server.join().unwrap(), ServerExit::Normal);
    }
}

fn offset(text: &str, position: &Value) -> usize {
    let line = position["line"].as_u64().unwrap() as usize;
    let column = position["character"].as_u64().unwrap() as usize;
    let start = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(index, _)| index + 1))
        .nth(line)
        .expect("line in range");
    let mut units = 0;
    for (index, character) in text[start..].char_indices() {
        if column == units {
            return start + index;
        }
        assert!(!matches!(character, '\n' | '\r'));
        units += character.len_utf16();
        assert!(units <= column, "split surrogate pair");
    }
    assert_eq!(units, column);
    text.len()
}

pub(super) fn check_edit(edit: &Value, text: &str, expected: &str, version: i32) {
    if edit.is_null() {
        assert!(text == expected);
        return;
    }
    let changes = edit["documentChanges"].as_array().unwrap();
    let [change] = changes.as_slice() else {
        panic!("expected a single document")
    };
    assert_eq!(change["textDocument"], json!({"uri":URI,"version":version}));
    let edits = change["edits"].as_array().unwrap();
    if text == expected {
        assert!(edits.is_empty());
        return;
    }
    let [edit] = edits.as_slice() else {
        panic!("expected a single enclosing edit")
    };
    let start = offset(text, &edit["range"]["start"]);
    let end = offset(text, &edit["range"]["end"]);
    let mut result = text.to_owned();
    result.replace_range(start..end, edit["newText"].as_str().unwrap());
    assert!(result == expected, "repair differs from expected bytes");
}

pub(super) fn verify_diagnostics(mode: &str, text: &str) {
    if mode == "edited" {
        let (previous, change) = instructions::before_edit(text);
        let mut client = Client::open("", &previous, &diagnostics(&previous));
        client.notify("textDocument/didChange", change);
        client.check_diagnostics(2, &diagnostics(text));
        client.close();
    } else {
        Client::open("", text, &diagnostics(text)).close();
    }
}

pub(super) fn verify_lsp(route: &str, text: &str, expected: &str, manual: Option<(usize, usize)>) {
    let original = diagnostics(text);
    let repaired = (text != expected).then(|| diagnostics(expected));
    for ranged in [true, false] {
        let mut client = Client::open(route, text, &original);
        let edit = client.fix(route, text, expected, 1);
        if let Some(repaired) = &repaired {
            let change = if ranged {
                json!({"range":edit["range"],"text":edit["newText"]})
            } else {
                json!({"text":expected})
            };
            client.notify(
                "textDocument/didChange",
                json!({
                    "textDocument":{"uri":URI,"version":2},"contentChanges":[change]
                }),
            );
            client.check_diagnostics(2, repaired);
            client.fix(route, expected, expected, 2);
        }
        let findings = client.published.as_array().unwrap();
        if let Some((line, character)) = manual {
            let [finding] = findings.as_slice() else {
                panic!("expected exactly one manual DATA finding, got {findings:?}");
            };
            assert_eq!(finding["code"], "dataFraming");
            assert_eq!(
                finding["range"]["start"],
                json!({ "line": line, "character": character })
            );
        } else {
            assert!(findings.is_empty(), "unexpected findings after Fix All");
        }
        client.close();
        if repaired.is_none() {
            break;
        }
    }
}
