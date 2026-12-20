#![allow(clippy::needless_return)]
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct Daemon {
    child: Child,
    root: PathBuf,
    pipe: String,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn start_daemon(tag: &str) -> Daemon {
    let root =
        std::env::temp_dir().join(format!("air8783h-smsd-test-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("home")).unwrap();
    let replay = root.join("replay.log");
    let lines = [
        r#"[0.1] I/user.SMSPC {"type":"ready","ver":"4.2.0"!"#,
        r#"[0.2] I/user.SMSPC {"type":"alive","n":1!"#,
        r#"[0.3] I/user.SMSPC {"type":"sms","id":"pipe-smoke-1","from":"10000000000","text":"hello-pipe-smoke","meta_time":""!"#,
        r#"[0.4] I/user.SMSPC {"type":"sms","cached":1,"id":"pipe-smoke-2","from":"10000000001","text":"cached replay check","meta_time":"0"!"#,
        r#"[0.5] I/user.SMSPC {"type":"cache","flushed":1,"pending":0!"#,
    ];
    fs::write(&replay, lines.join("\r\n") + "\r\n").unwrap();
    let pipe = format!("air8783h-smsd-v1-test-{tag}-{}", std::process::id());
    let stderr_file = fs::File::create(root.join("daemon.err")).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_smsd"))
        .arg("run")
        .env("AIR8783H_SMSD_HOME", root.join("home"))
        .env("AIR8783H_SMSD_PIPE", format!(r"\\.\pipe\{pipe}"))
        .env("AIR8783H_SMSD_REPLAY", &replay)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .unwrap();
    Daemon { child, root, pipe }
}

fn connect(daemon: &Daemon) -> std::fs::File {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!(r"\\.\pipe\{}", daemon.pipe))
        {
            Ok(file) => return file,
            Err(error) if Instant::now() < deadline => {
                let _ = error;
                thread::sleep(Duration::from_millis(40));
            }
            Err(error) => panic!("cannot connect to daemon pipe: {error}"),
        }
    }
}

fn rpc(
    writer: &mut std::fs::File,
    reader: &mut BufReader<std::fs::File>,
    id: &str,
    method: &str,
    params: Value,
) -> Value {
    let request = json!({"v": 1, "id": id, "method": method, "params": params});
    let mut text = serde_json::to_string(&request).unwrap();
    text.push('\n');
    eprintln!("client: before write {id}");
    writer.write_all(text.as_bytes()).unwrap();
    eprintln!("client: before flush {id}");
    writer.flush().unwrap();
    eprintln!("client: before read {id}");
    for _ in 0..20 {
        let mut line = String::new();
        let read = reader.read_line(&mut line).unwrap();
        eprintln!("client: read bytes {read} for {id}");
        assert!(read > 0, "pipe closed while waiting for {id}");
        let value: Value = serde_json::from_str(&line).unwrap();
        if value.get("event").is_some() {
            continue;
        }
        if value.get("id").and_then(Value::as_str) == Some(id) {
            return value;
        }
    }
    panic!("no response for {id}");
}

#[test]
fn receive_store_ipc_mark_read_search_settings_and_receive_only() {
    let mut daemon = start_daemon("smoke");
    let file = connect(&daemon);
    let read_file = file.try_clone().unwrap();
    let mut writer = file;
    let mut reader = BufReader::new(read_file);

    let hello = rpc(
        &mut writer,
        &mut reader,
        "h",
        "system.hello",
        json!({"protocolMin":1,"protocolMax":1,"clientKind":"tauri","clientVersion":"test"}),
    );
    assert_eq!(hello["ok"], true);
    assert_eq!(hello["result"]["protocol"], 1);
    assert_eq!(hello["result"]["capabilities"]["smsTx"], false);
    assert_eq!(hello["result"]["capabilities"]["smsReceive"], true);

    let snap = rpc(&mut writer, &mut reader, "s", "snapshot.get", json!({}));
    assert_eq!(snap["ok"], true);
    assert_eq!(snap["result"]["stats"]["messages"], 2);
    assert_eq!(snap["result"]["stats"]["conversations"], 2);
    assert_eq!(snap["result"]["connection"]["state"], "online");
    assert_eq!(snap["result"]["connection"]["firmwareVersion"], "4.2.0");

    let list = rpc(
        &mut writer,
        &mut reader,
        "l",
        "messages.list",
        json!({"peer":"10000000000","limit":50}),
    );
    assert_eq!(list["ok"], true);
    assert_eq!(list["result"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["result"]["items"][0]["body"], "hello-pipe-smoke");

    let public_id = list["result"]["items"][0]["id"].as_str().unwrap();
    let mark = rpc(
        &mut writer,
        &mut reader,
        "m",
        "conversation.markRead",
        json!({"peer":"10000000000","throughId":public_id}),
    );
    assert_eq!(mark["ok"], true);
    assert_eq!(mark["result"]["changed"], true);
    assert_eq!(mark["result"]["unreadCount"], 0);

    let search = rpc(
        &mut writer,
        &mut reader,
        "q",
        "conversations.search",
        json!({"query":"cached"}),
    );
    assert_eq!(search["ok"], true);
    assert_eq!(search["result"]["peers"], json!(["10000000001"]));

    let quote = rpc(
        &mut writer,
        &mut reader,
        "sq",
        "send.quote",
        json!({"peer":"10000000000","body":"must not send"}),
    );
    assert_eq!(quote["ok"], false);
    assert_eq!(quote["error"]["code"], "SEND_UNAVAILABLE_FIRMWARE");
    let submit = rpc(
        &mut writer,
        &mut reader,
        "ss",
        "send.submit",
        json!({"requestId":"r","quoteId":"q","peer":"10000000000","body":"x","confirmed":true}),
    );
    assert_eq!(submit["error"]["code"], "SEND_UNAVAILABLE_FIRMWARE");

    let before = rpc(&mut writer, &mut reader, "b", "snapshot.get", json!({}));
    let set = rpc(
        &mut writer,
        &mut reader,
        "u",
        "settings.update",
        json!({"patch":{"background":"smoke.jpg","dim":"weak"}}),
    );
    assert_eq!(set["ok"], true);
    assert_eq!(set["result"]["background"], "smoke.jpg");
    let after = rpc(&mut writer, &mut reader, "a", "snapshot.get", json!({}));
    assert!(
        after["result"]["revision"].as_u64().unwrap()
            > before["result"]["revision"].as_u64().unwrap()
    );

    let stop = rpc(
        &mut writer,
        &mut reader,
        "stop",
        "system.shutdown",
        json!({}),
    );
    assert_eq!(stop["ok"], true);
    drop(writer);
    drop(reader);
    let deadline = Instant::now() + Duration::from_secs(8);
    let status = loop {
        if let Some(status) = daemon.child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not exit after shutdown"
        );
        thread::sleep(Duration::from_millis(40));
    };
    assert!(status.success(), "daemon exit failed: {status}");
}

#[test]
fn rejects_unauthenticated_and_bad_frames_without_crashing() {
    let daemon = start_daemon("auth");
    let file = connect(&daemon);
    let read_file = file.try_clone().unwrap();
    let mut writer = file;
    let mut reader = BufReader::new(read_file);
    let auth = rpc(&mut writer, &mut reader, "x", "snapshot.get", json!({}));
    assert_eq!(auth["ok"], false);
    assert_eq!(auth["error"]["code"], "NOT_AUTHENTICATED");
    writer.write_all(b"not-json\n").unwrap();
    writer.flush().unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let bad: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(bad["ok"], false);
    assert_eq!(bad["error"]["code"], "BAD_FRAME");
}
