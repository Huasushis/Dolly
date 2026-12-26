//! Attachments: contents that are too large for a message, such as an image.
//!
//! A module stores an attachment in chunks and gets a **handle**, a text that
//! names it. It then sends the handle as an entry of a message, in the format
//! [`FORMAT`]. A handle by itself permits nothing. A module may read an
//! attachment while
//!
//! * a message that refers to it is the first waiting one of an input at which
//!   the module accepts attachments, or
//! * the module holds it. A module holds what it has just stored, until it
//!   sends it or ends, and what its last commits asked to hold.
//!
//! When no message refers to an attachment and no module holds it, it is
//! deleted, a few chunks at a time.

use crate::{Flush, Mirror, Result, Store, StoreError, Writer, hex, unhex};
use dolly_wire::{ErrorCode, Message, Rejection};
use std::collections::{BTreeMap, BTreeSet};

pub use dolly_wire::protocol::{CHUNK, MAX_ATTACHMENT};
/// Name of the format of a handle, and of the protocol feature.
pub const FORMAT: &str = dolly_wire::protocol::BYTES;

/// Attachments a module may have stored, but neither sent nor held.
const MAX_UNUSED: usize = 16;
/// Chunks deleted in one step. A step has to be short.
const DELETED_AT_ONCE: i64 = 32;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Attachment {
    pub size: u64,
    /// Bytes stored so far.
    pub stored: u64,
    pub complete: bool,
    /// Messages that refer to it.
    pub mentions: usize,
    /// Modules that hold it, and whether they do so beyond their process.
    pub holders: BTreeMap<String, bool>,
}

fn reject<T>(code: ErrorCode, message: impl Into<String>) -> Result<T> {
    Err(StoreError::Rejected(Rejection::new(code, message)))
}

fn chunks(size: u64) -> u64 {
    size.div_ceil(CHUNK)
}

impl Store {
    fn handle(&self, id: u64) -> String {
        let tag = self.keyed(&[b"attachment", &id.to_be_bytes()]);
        hex(&tag) + &hex(&(id ^ self.mask(&tag)).to_be_bytes())
    }

    fn find_attachment(&self, handle: &str) -> Option<u64> {
        let bytes = unhex(handle).filter(|b| b.len() == 24)?;
        let (tag, masked) = bytes.split_at(16);
        let tag: [u8; 16] = tag.try_into().expect("16 bytes");
        let id = u64::from_be_bytes(masked.try_into().expect("8 bytes")) ^ self.mask(&tag);
        (self.handle(id) == handle && self.mirror.attachments.contains_key(&id)).then_some(id)
    }

    /// Finds what a module may read now. `inputs` are those at which it
    /// accepts attachments. The answer does not tell whether a handle exists.
    fn readable(&self, module: &str, inputs: &[String], handle: &str) -> Result<u64> {
        let found = self.find_attachment(handle).filter(|id| {
            self.mirror.attachments[id].holders.contains_key(module)
                || inputs.iter().any(|input| self.is_in_head(module, input, *id))
        });
        found.map_or_else(
            || reject(ErrorCode::Denied, "this module may not read such an attachment"),
            Ok,
        )
    }

    fn is_in_head(&self, module: &str, input: &str, id: u64) -> bool {
        let sources = self.mirror.subscriptions.get(&format!("{module}.{input}"));
        sources.into_iter().flatten().any(|(hub, s)| {
            s.items() > 0 && {
                let item = self.mirror.hubs[hub].item(s.consumed + 1);
                let key = (item.module.clone(), item.version);
                self.mirror.mentioned.get(&key).is_some_and(|ids| ids.contains(&id))
            }
        })
    }

    fn check_generation(&self, module: &str, generation: u64) -> Result<()> {
        if self.module(module)?.generation != generation {
            return reject(ErrorCode::Fenced, "a newer process has taken over this module");
        }
        Ok(())
    }

    /// Begins to store an attachment and returns its handle.
    pub fn begin_attachment(&mut self, module: &str, generation: u64, size: u64) -> Result<String> {
        self.check_generation(module, generation)?;
        if size > MAX_ATTACHMENT || size > self.limits.store_bytes {
            let limit = MAX_ATTACHMENT.min(self.limits.store_bytes);
            return reject(
                ErrorCode::TooLarge,
                format!("an attachment is limited to {limit} bytes"),
            );
        }
        let unused =
            self.mirror.attachments.values().filter(|a| a.holders.get(module) == Some(&false));
        if unused.count() >= MAX_UNUSED {
            let text = format!("{MAX_UNUSED} attachments were stored, but neither sent nor held");
            return reject(ErrorCode::Denied, text);
        }
        if self.used_bytes()? + size > self.limits.store_bytes {
            return reject(ErrorCode::WouldBlock, "the storage limit of the instance is reached");
        }
        let complete = size == 0;
        let id = self.transact(Flush::Later, |w, _| {
            w.one(
                "INSERT INTO attachment(size, stored, complete) VALUES (?1, 0, ?2)",
                (size as i64, complete),
            )?;
            let id = w.transaction.last_insert_rowid();
            w.one(
                "INSERT INTO holder(attachment, module, lasting) VALUES (?1, ?2, 0)",
                (id, module),
            )?;
            Ok(id as u64)
        })?;
        let holders = BTreeMap::from([(module.to_string(), false)]);
        let new = Attachment { size, stored: 0, complete, mentions: 0, holders };
        self.mirror.attachments.insert(id, new);
        Ok(self.handle(id))
    }

    fn incomplete(&self, module: &str, handle: &str) -> Result<u64> {
        let own = |id: &u64| self.mirror.attachments[id].holders.get(module) == Some(&false);
        match self.find_attachment(handle).filter(own) {
            Some(id) => Ok(id),
            None => reject(ErrorCode::Denied, "this process is not storing such an attachment"),
        }
    }

    /// Stores the next chunk. All chunks have [`CHUNK`] bytes, except the last.
    /// Repeating one is harmless if its contents are the same.
    pub fn put_chunk(
        &mut self,
        module: &str,
        generation: u64,
        handle: &str,
        offset: u64,
        data: &[u8],
    ) -> Result<()> {
        self.check_generation(module, generation)?;
        let id = self.incomplete(module, handle)?;
        let Attachment { size, stored, .. } = self.mirror.attachments[&id];
        let expected = CHUNK.min(size.saturating_sub(offset));
        if !offset.is_multiple_of(CHUNK) || data.len() as u64 != expected || expected == 0 {
            let text = format!(
                "the attachment has {size} bytes, in chunks of {CHUNK}; at {offset} there have to \
                 be {expected}"
            );
            return reject(ErrorCode::BadShape, text);
        }
        let number = offset / CHUNK;
        if offset < stored {
            let sql = "SELECT data = ?3 FROM chunk WHERE attachment = ?1 AND number = ?2";
            let same: bool = self
                .db
                .prepare_cached(sql)?
                .query_row((id as i64, number as i64, data), |r| r.get(0))?;
            if !same {
                return reject(ErrorCode::Conflict, "other contents were stored at this offset");
            }
            return Ok(());
        }
        if offset != stored {
            return reject(ErrorCode::BadShape, format!("the next chunk begins at {stored}"));
        }
        if self.is_full()? {
            return reject(ErrorCode::WouldBlock, "the storage limit of the instance is reached");
        }
        let now = stored + expected;
        self.transact(Flush::Later, |w, _| {
            w.one("INSERT INTO chunk VALUES (?1, ?2, ?3)", (id as i64, number as i64, data))?;
            w.one(
                "UPDATE attachment SET stored = ?2, complete = ?3 WHERE id = ?1",
                (id as i64, now as i64, now == size),
            )
        })?;
        let a = self.mirror.attachments.get_mut(&id).expect("found above");
        a.stored = now;
        a.complete = now == size;
        Ok(())
    }

    /// Reads up to [`CHUNK`] bytes. Returns them with the size of the whole.
    pub fn read_attachment(
        &self,
        module: &str,
        generation: u64,
        inputs: &[String],
        handle: &str,
        offset: u64,
        length: u64,
    ) -> Result<(Vec<u8>, u64)> {
        self.check_generation(module, generation)?;
        let id = self.readable(module, inputs, handle)?;
        let a = &self.mirror.attachments[&id];
        if !a.complete {
            return reject(ErrorCode::BadShape, "the attachment is not complete");
        }
        let end = a.size.min(offset.saturating_add(length.min(CHUNK)));
        let mut found = Vec::new();
        let mut at = offset;
        while at < end {
            let (number, within) = (at / CHUNK, at % CHUNK);
            let wanted = (end - at).min(CHUNK - within);
            let sql =
                "SELECT substr(data, ?3, ?4) FROM chunk WHERE attachment = ?1 AND number = ?2";
            let part: Vec<u8> =
                self.db.prepare_cached(sql)?.query_row(
                    (id as i64, number as i64, within as i64 + 1, wanted as i64),
                    |r| r.get(0),
                )?;
            if part.len() as u64 != wanted {
                return Err(StoreError::Corrupt(format!("attachment {id} is not complete")));
            }
            found.extend(part);
            at += wanted;
        }
        Ok((found, a.size))
    }

    /// Deletes a few chunks that nobody needs any more. Returns whether there
    /// was anything to do.
    pub fn collect_garbage(&mut self) -> Result<bool> {
        let Some(id) = self.mirror.garbage.first().copied() else { return Ok(false) };
        let deleted = self.transact(Flush::Later, |w, _| {
            w.run(
                "DELETE FROM chunk WHERE attachment = ?1 AND number IN
                     (SELECT number FROM chunk WHERE attachment = ?1 LIMIT ?2)",
                (id as i64, DELETED_AT_ONCE),
            )
        })?;
        if (deleted as i64) < DELETED_AT_ONCE {
            self.mirror.garbage.remove(&id);
        } else {
            let sql = "SELECT EXISTS (SELECT 1 FROM chunk WHERE attachment = ?1)";
            let more: bool = self.db.prepare_cached(sql)?.query_row([id as i64], |r| r.get(0))?;
            if !more {
                self.mirror.garbage.remove(&id);
            }
        }
        Ok(true)
    }

    pub fn has_garbage(&self) -> bool {
        !self.mirror.garbage.is_empty()
    }

    /// The attachments that a module holds beyond its process.
    pub fn held(&self, module: &str) -> Vec<String> {
        let lasting = |a: &Attachment| a.holders.get(module) == Some(&true);
        let all = self.mirror.attachments.iter().filter(|(_, a)| lasting(a));
        all.map(|(id, _)| self.handle(*id)).collect()
    }

    /// Everything a module holds, also only for as long as its process.
    pub fn held_now(&self, module: &str) -> Vec<String> {
        let all = self.mirror.attachments.iter().filter(|(_, a)| a.holders.contains_key(module));
        all.map(|(id, _)| self.handle(*id)).collect()
    }

    /// The attachments a message refers to. Its sender must be able to read
    /// each of them.
    pub(crate) fn mentions(
        &self,
        module: &str,
        inputs: &[String],
        message: &Message,
    ) -> Result<BTreeSet<u64>> {
        let mut found = BTreeSet::new();
        for (key, value) in message.data() {
            if message.format_of(key) != Some(FORMAT) {
                continue;
            }
            let Some(handle) = value.as_str() else {
                return reject(ErrorCode::BadShape, format!("{key:?} is not a handle"));
            };
            found.insert(self.complete_and_readable(module, inputs, handle)?);
        }
        Ok(found)
    }

    pub(crate) fn complete_and_readable(
        &self,
        module: &str,
        inputs: &[String],
        handle: &str,
    ) -> Result<u64> {
        let id = self.readable(module, inputs, handle)?;
        if !self.mirror.attachments[&id].complete {
            return reject(ErrorCode::BadShape, "the attachment is not complete");
        }
        Ok(id)
    }
}

/// A change to who needs an attachment, prepared before a transaction, written
/// in it, and carried out in memory after it.
#[derive(Debug, Default)]
pub(crate) struct Needs {
    /// Messages that begin to refer to attachments.
    pub mention: Option<((std::sync::Arc<str>, u64), BTreeSet<u64>)>,
    /// Messages that are gone.
    pub finished: Vec<(std::sync::Arc<str>, u64)>,
    /// A module, and for each attachment whether it holds it from now on, and
    /// if so, whether beyond its process.
    pub hold: Vec<(String, u64, Option<bool>)>,
}

impl Needs {
    /// The attachments of which nobody has any need after this change.
    fn unneeded(&self, mirror: &Mirror) -> Vec<u64> {
        let mut touched: BTreeSet<u64> = self.hold.iter().map(|(_, id, _)| *id).collect();
        for key in &self.finished {
            touched.extend(mirror.mentioned.get(key).into_iter().flatten());
        }
        touched.retain(|id| {
            let a = &mirror.attachments[id];
            let gone = self.finished.iter();
            let gone = gone.filter(|k| mirror.mentioned.get(*k).is_some_and(|i| i.contains(id)));
            let new = self.mention.as_ref().is_some_and(|(_, ids)| ids.contains(id));
            let mut holders = a.holders.clone();
            for (module, _, state) in self.hold.iter().filter(|(_, i, _)| i == id) {
                match state {
                    Some(lasting) => holders.insert(module.clone(), *lasting),
                    None => holders.remove(module),
                };
            }
            a.mentions + usize::from(new) == gone.count() && holders.is_empty()
        });
        touched.into_iter().collect()
    }

    pub fn write(&self, w: &Writer, mirror: &Mirror) -> Result<()> {
        if let Some(((module, version), ids)) = &self.mention {
            for id in ids {
                let sql = "INSERT INTO mention(module, version, attachment) VALUES (?1, ?2, ?3)";
                w.one(sql, (&**module, *version as i64, *id as i64))?;
            }
        }
        for key in self.finished.iter().filter(|k| mirror.mentioned.contains_key(*k)) {
            let sql = "DELETE FROM mention WHERE module = ?1 AND version = ?2";
            w.run(sql, (&*key.0, key.1 as i64))?;
        }
        for (module, id, state) in &self.hold {
            match state {
                Some(lasting) => w.one(
                    "INSERT OR REPLACE INTO holder(attachment, module, lasting) VALUES (?1, ?2, ?3)",
                    (*id as i64, module, *lasting),
                )?,
                None => w.one(
                    "DELETE FROM holder WHERE attachment = ?1 AND module = ?2",
                    (*id as i64, module),
                )?,
            }
        }
        for id in self.unneeded(mirror) {
            w.one("DELETE FROM attachment WHERE id = ?1", [id as i64])?;
        }
        Ok(())
    }

    pub fn carry_out(self, mirror: &mut Mirror) {
        let unneeded = self.unneeded(mirror);
        if let Some((key, ids)) = self.mention
            && !ids.is_empty()
        {
            for id in &ids {
                mirror.attachments.get_mut(id).expect("checked before").mentions += 1;
            }
            mirror.mentioned.insert(key, ids);
        }
        for key in &self.finished {
            for id in mirror.mentioned.remove(key).into_iter().flatten() {
                mirror.attachments.get_mut(&id).expect("counted when sent").mentions -= 1;
            }
        }
        for (module, id, state) in self.hold {
            let holders = &mut mirror.attachments.get_mut(&id).expect("checked before").holders;
            match state {
                Some(lasting) => holders.insert(module, lasting),
                None => holders.remove(&module),
            };
        }
        for id in unneeded {
            let gone = mirror.attachments.remove(&id).expect("checked before");
            if chunks(gone.stored) > 0 {
                mirror.garbage.insert(id);
            }
        }
    }
}
