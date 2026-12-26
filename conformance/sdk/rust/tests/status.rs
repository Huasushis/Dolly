//! A receipt that expired must reach the caller as such.

use dolly_module::{Connection, json};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

#[test]
fn the_connection_preserves_every_message_status() {
    let (client, mut host) = UnixStream::pair().unwrap();
    host.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let connection = Connection::new(client.try_clone().unwrap(), client);
    let statuses = ["queued", "published", "expired", "unknown"];
    for (i, status) in statuses.into_iter().enumerate() {
        let id = i + 1;
        let parameters = json!({"ref": "message"});
        let pending = connection.submit("status", parameters.clone()).unwrap();
        let mut header = [0; 4];
        host.read_exact(&mut header).unwrap();
        let mut body = vec![0; u32::from_be_bytes(header) as usize];
        host.read_exact(&mut body).unwrap();
        let expected = json!({"id": id, "op": "status", "p": parameters});
        assert_eq!(body, expected.to_string().as_bytes());
        let reply = json!({"id": id, "ok": {"clock": 10, "status": status}}).to_string();
        host.write_all(&(reply.len() as u32).to_be_bytes()).unwrap();
        host.write_all(reply.as_bytes()).unwrap();
        assert_eq!(pending.wait().unwrap()["status"], status);
    }
}
