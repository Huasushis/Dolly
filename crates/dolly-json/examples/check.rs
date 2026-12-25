//! Reads one hexadecimal-encoded document per line. Prints its canonical form,
//! or `!` if it is refused. Used by `conformance/check_strict_json.py`.

use std::io::{BufRead, BufWriter, Write};

fn main() {
    let mut out = BufWriter::new(std::io::stdout().lock());
    for line in std::io::stdin().lock().lines() {
        let line = line.expect("readable input");
        let byte = |i| u8::from_str_radix(&line[i..i + 2], 16).expect("hexadecimal");
        let input: Vec<u8> = (0..line.len()).step_by(2).map(byte).collect();
        match dolly_json::parse(&input) {
            Ok(value) => writeln!(out, "{}", dolly_json::canonical(&value)),
            Err(_) => writeln!(out, "!"),
        }
        .expect("writable output");
    }
}
