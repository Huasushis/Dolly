//! Replay the same host transcript as the Python and Node.js checks.
use dolly_module::{Config, Connection, Module, Value, json};
use serde::Deserialize;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

fn serve(mut host: UnixStream) {
    host.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let frames: Value = include_str!("../../reply.json").parse().unwrap();
    for frame in frames.as_array().unwrap() {
        let mut header = [0; 4];
        host.read_exact(&mut header).unwrap();
        let mut body = vec![0; u32::from_be_bytes(header) as usize];
        host.read_exact(&mut body).unwrap();
        let request: Value = std::str::from_utf8(&body).unwrap().parse().unwrap();
        assert_eq!(request["op"], frame["op"]);
        if let Some(p) = frame.get("p") {
            assert_eq!(&request["p"], p);
        }
        if frame["op"] == "wait" {
            assert_eq!(request["p"]["seen"], frame["seen"]);
        }
        let field = if frame.get("error").is_some() { "error" } else { "ok" };
        let reply = json!({"id":request["id"],(field):frame[field]}).to_string();
        host.write_all(&(reply.len() as u32).to_be_bytes()).unwrap();
        host.write_all(reply.as_bytes()).unwrap();
    }
}

#[test]
fn replies_require_both_ports_and_consumption() {
    let (client, host) = UnixStream::pair().unwrap();
    let connection = Connection::new(client.try_clone().unwrap(), client);
    let config = Config::deserialize(json!({
        "module":"M", "mid":"m", "package":"probe", "release":"1.0.0",
        "run":"r", "start":"resident", "values":{}, "services":{}, "actions":["act"],
        "connected":{"in":["x","y"],"out":["o","q","finish"]}
    }))
    .unwrap();
    let mut module = Module::with(
        config,
        connection,
        &[("x", &["json"]), ("y", &["json"])],
        &[("o", &["json"]), ("q", &["json"]), ("finish", &["json"])],
    )
    .unwrap();
    module.on_writable("o", |_| panic!("the output only permits a reply"));
    module.on_action("act", Some("o"), |_| panic!("an action consumes no input"));
    module.on_message("y", Some("o"), |_| panic!("wrong input"));
    module.on_message("x", Some("q"), |_| panic!("wrong output"));
    let mut calls = 0;
    module.on_message("x", Some("o"), move |step| {
        calls += 1;
        if calls == 2 {
            step.keep();
        }
        step.send("o", json!({"n":calls}))
    });
    module.on_writable("q", |step| step.send("q", json!({"n":3})));
    module.on_writable("finish", |step| {
        step.remote().stop();
        Ok(())
    });
    let worker = std::thread::spawn(move || serve(host));
    let result = module.run();
    worker.join().unwrap();
    result.unwrap();
}
