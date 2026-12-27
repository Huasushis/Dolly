//! Uses every feature of the Rust SDK. See ../README.md.

use dolly_module::{BYTES, Module, Remote, Result, json};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

#[derive(Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    readings: Vec<u64>,
    #[serde(default)]
    updates: u64,
    starts: u64,
    stops: u64,
    echoes: u64,
    extras: u64,
    ticks: u64,
    released: u64,
    accepted: u64,
    jobs: BTreeMap<String, u64>,
    finished: Vec<u64>,
    album: BTreeMap<String, String>,
    shown: u64,
}

fn work(remote: &Remote, reference: String, ms: u64) {
    let pause = move || std::thread::sleep(Duration::from_millis(ms));
    remote.in_background(pause, move |step, ()| {
        let mut state: State = step.read_state()?;
        let ms = state.jobs.remove(&reference).ok_or("an unknown job finished")?;
        state.finished.push(ms);
        step.write_state(&state)
    });
}

fn main() -> Result<()> {
    let j: &[&str] = &["text", "json"];
    let with_bytes: &[&str] = &["text", "json", BYTES];
    let mut module = Module::new(
        &[
            ("echo", j),
            ("echoed", j),
            ("hold", j),
            ("release", j),
            ("slow", j),
            ("later", j),
            ("kinds", j),
            ("store", with_bytes),
        ],
        &[
            ("echoed", j),
            ("held", j),
            ("done", j),
            ("rung", j),
            ("seen", &["text", "json", "image/png"]),
            ("extra", j),
            ("stored", with_bytes),
        ],
    )?;
    let value = |name: &str| module.config().values[name].as_u64().unwrap_or(0);
    let (ticks, extras) = (value("ticks"), value("extras"));

    let reading = value("reading");
    let check_source = module.config().values["checkSource"] == true;
    module.on_start(move |step| {
        let mut state: State = step.read_state()?;
        state.starts += 1;
        if reading > 0 {
            step.set_current("echoed", json!(reading))?;
            if state.starts == 1 {
                step.send("echoed", json!({"v":reading}))?;
            }
        }
        for (reference, ms) in &state.jobs {
            work(step.remote(), reference.clone(), *ms);
        }
        step.write_state(&state)
    });
    module.on_stop(|step| {
        let mut state: State = step.read_state()?;
        state.stops += 1;
        step.write_state(&state)
    });
    module.on_change("echo", None, |step| {
        let mut state: State = step.read_state()?;
        let rows = step.current("echo")?.to_vec();
        assert_eq!(rows, step.current("echo")?);
        state.readings = rows.iter().map(|r| r.value.as_u64().unwrap()).collect();
        state.readings.sort_unstable();
        state.updates += 1;
        step.write_state(&state)
    });
    for input in ["echo", "echoed"] {
        module.on_message(input, Some("echoed"), move |step| {
            if check_source {
                let sender = step.source().cloned().expect("source");
                let v = step.message().data["v"].clone();
                assert!(step.current("echo")?.iter().any(|r| r.source == sender && r.value == v));
            }
            let mut state: State = step.read_state()?;
            state.echoes += 1;
            let answer = json!({"v": step.message().data["v"], "n": state.echoes});
            step.write_state(&state)?;
            step.send("echoed", answer)
        });
    }
    module.on_message("hold", Some("held"), |step| {
        let mut state: State = step.read_state()?;
        if state.released == 0 {
            step.keep();
            return Ok(());
        }
        state.released -= 1;
        step.write_state(&state)?;
        let data = json!(step.message().data);
        step.send("held", data)
    });
    module.on_message("release", None, |step| {
        let mut state: State = step.read_state()?;
        state.released += 1;
        step.write_state(&state)
    });
    module.on_message("slow", None, |step| {
        let mut state: State = step.read_state()?;
        let reference = step.message().reference.clone();
        let ms = step.message().data["ms"].as_u64().ok_or("\"ms\" is not a number")?;
        state.accepted += 1;
        state.jobs.insert(reference.clone(), ms);
        work(step.remote(), reference, ms);
        step.write_state(&state)
    });
    module.on_writable("done", |step| {
        let mut state: State = step.read_state()?;
        if state.finished.is_empty() {
            return Ok(());
        }
        let ms = state.finished.remove(0);
        step.write_state(&state)?;
        step.send("done", json!({"ms": ms}))
    });
    module.on_message("later", None, |step| {
        let ms = step.message().data["ms"].as_u64().ok_or("\"ms\" is not a number")?;
        let ring = move |step: &mut dolly_module::Step| step.send("rung", json!({"ms": ms}));
        step.remote().call_later(Duration::from_millis(ms), ring);
        Ok(())
    });
    if ticks > 0 {
        module.every(Duration::from_millis(50), move |step| {
            let mut state: State = step.read_state()?;
            if state.ticks < ticks {
                state.ticks += 1;
                step.write_state(&state)?;
                step.send("rung", json!({"tick": state.ticks}))?;
            }
            Ok(())
        });
    }
    module.on_message("kinds", Some("seen"), |step| {
        let m = step.message().clone();
        if m.data.get("send").is_some_and(|v| v == "typed") {
            let message = json!({"data": {"x": "AAEC"}, "type": {"x": "image/png"},
                                 "alt": {"x": "three bytes"}});
            return step.send_message("seen", message);
        }
        let seen = json!({"data": m.data, "type": m.formats, "alt": m.alt, "missing": m.missing});
        step.send("seen", seen)
    });
    module.on_writable("extra", move |step| {
        let mut state: State = step.read_state()?;
        if state.extras < extras {
            state.extras += 1;
            step.write_state(&state)?;
            step.send("extra", json!({"number": state.extras}))?;
        }
        Ok(())
    });
    module.on_message("store", Some("stored"), |step| {
        let mut state: State = step.read_state()?;
        let name = step.message().data["name"].as_str().ok_or("no name")?.to_string();
        let photo = step.attachment("photo")?;
        state.album.insert(name.clone(), photo.handle().to_string());
        step.hold(&photo);
        step.write_state(&state)?;
        let contents = photo.read()?;
        let loud = step.remote().store_attachment(&contents.to_ascii_uppercase())?;
        let data = json!({"name": name, "size": contents.len(), "photo": loud});
        step.send_message("stored", json!({"data": data, "type": {"photo": BYTES}}))
    });
    module.on_action("show", Some("stored"), |step| {
        let mut state: State = step.read_state()?;
        let name = step.action().values["name"].as_str().ok_or("no name")?.to_string();
        let handle = state.album.remove(&name).ok_or("nothing has this name")?;
        let photo = step.remote().attachment(&handle);
        step.release(&handle);
        state.shown += 1;
        step.write_state(&state)?;
        let data = json!({"name": name, "size": photo.read()?.len(), "photo": photo});
        step.send_message("stored", json!({"data": data, "type": {"photo": BYTES}}))
    });
    if let Some(folder) = module.config().folders.get("shared") {
        // The text arrives in one file and leaves, with the secret, in another.
        let text = std::fs::read_to_string(folder.join("in.txt"))?;
        let secret = module.secret("key").ok_or("no secret")?;
        std::fs::write(folder.join("out.txt"), format!("{text} {secret}"))?;
    }
    if let Some(listener) = module.listener("talk") {
        std::thread::spawn(move || -> std::io::Result<()> {
            use std::io::{Read, Write};
            loop {
                let (mut connection, _) = listener.accept()?;
                let mut heard = [0; 5];
                connection.read_exact(&mut heard)?;
                connection.write_all(&[b"heard ", &heard[..]].concat())?;
            }
        });
    }
    module.run()
}
