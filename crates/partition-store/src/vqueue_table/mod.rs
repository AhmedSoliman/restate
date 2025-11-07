// Copyright (c) 2023 - 2025 Restate Software, Inc., Restate GmbH.
// All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

mod inbox;
mod metadata;
mod reader;
mod running_reader;
mod waiting_reader;

pub use metadata::*;

use anyhow::Context;
use bilrost::{Message, OwnedMessage};
use bytes::{Buf, BufMut, BytesMut};
use rocksdb::{DBRawIteratorWithThreadMode, ReadOptions};
use tracing::error;

use restate_storage_api::StorageError;
use restate_storage_api::vqueue_table::metadata::{VQueueMeta, VQueueMetaUpdates};
use restate_storage_api::vqueue_table::{
    EntryCard, EntryId, EntryKind, InboxEntry, ReadVQueueTable, ScanVQueueTable, Stage, VisibleAt,
    WriteVQueueTable,
};
use restate_types::vqueue::{EffectivePriority, QueueInstance, QueueParent, VQueueId};

use self::inbox::{ActiveKey, InboxKey};
use crate::keys::{KeyCodec, KeyKind, TableKey};
use crate::{PartitionDb, PartitionStoreTransaction, StorageAccess};

impl KeyCodec for QueueParent {
    fn encode<B: BufMut>(&self, target: &mut B) {
        target.put_u16(self.as_u16());
    }

    fn decode<B: Buf>(source: &mut B) -> crate::Result<Self> {
        Ok(QueueParent::from_raw(source.get_u16()))
    }

    fn serialized_length(&self) -> usize {
        std::mem::size_of::<Self>()
    }
}

impl KeyCodec for QueueInstance {
    fn encode<B: BufMut>(&self, target: &mut B) {
        target.put_u32(self.as_u32());
    }

    fn decode<B: Buf>(source: &mut B) -> crate::Result<Self> {
        Ok(QueueInstance::from_raw(source.get_u32()))
    }

    fn serialized_length(&self) -> usize {
        std::mem::size_of::<Self>()
    }
}

impl KeyCodec for EffectivePriority {
    fn encode<B: BufMut>(&self, target: &mut B) {
        target.put_u8(*self as u8);
    }

    fn decode<B: Buf>(source: &mut B) -> crate::Result<Self> {
        let i: u8 = source.get_u8();
        Self::from_repr(i).ok_or_else(|| {
            StorageError::Generic(anyhow::anyhow!("Wrong value for EffectivePriority: {}", i))
        })
    }

    fn serialized_length(&self) -> usize {
        std::mem::size_of::<u8>()
    }
}

impl KeyCodec for VisibleAt {
    fn encode<B: BufMut>(&self, target: &mut B) {
        target.put_u64(self.as_u64());
    }

    fn decode<B: Buf>(source: &mut B) -> crate::Result<Self> {
        Ok(Self::from_raw(source.get_u64()))
    }

    fn serialized_length(&self) -> usize {
        std::mem::size_of::<u64>()
    }
}

impl KeyCodec for EntryId {
    fn encode<B: BufMut>(&self, target: &mut B) {
        target.put_slice(self.as_bytes());
    }

    fn decode<B: Buf>(source: &mut B) -> crate::Result<Self> {
        let mut buf = [0u8; 16];
        source.copy_to_slice(&mut buf);
        Ok(Self::from_bytes(buf))
    }

    fn serialized_length(&self) -> usize {
        std::mem::size_of::<[u8; 16]>()
    }
}

impl KeyCodec for EntryKind {
    fn encode<B: BufMut>(&self, target: &mut B) {
        target.put_u8(*self as u8);
    }

    fn decode<B: Buf>(source: &mut B) -> crate::Result<Self> {
        let i: u8 = source.get_u8();
        Self::from_repr(i).ok_or_else(|| {
            StorageError::Generic(anyhow::anyhow!("Wrong value for EntryKind: {}", i))
        })
    }

    fn serialized_length(&self) -> usize {
        std::mem::size_of::<Self>()
    }
}

impl KeyCodec for Stage {
    fn encode<B: BufMut>(&self, target: &mut B) {
        target.put_u8(*self as u8);
    }

    fn decode<B: Buf>(source: &mut B) -> crate::Result<Self> {
        let i: u8 = source.get_u8();
        Self::from_repr(i)
            .ok_or_else(|| StorageError::Generic(anyhow::anyhow!("Wrong value for Stage: {}", i)))
    }

    fn serialized_length(&self) -> usize {
        std::mem::size_of::<Self>()
    }
}

impl ScanVQueueTable for PartitionDb {
    fn scan_active_vqueues(
        &self,
        mut on_item: impl FnMut(VQueueId, VQueueMeta),
    ) -> Result<(), StorageError> {
        const BATCH_SIZE: usize = 1000;
        // read the active vqueues list
        let mut iterator_opts = ReadOptions::default();
        // NOTE: Cannot use key prefixes because the prefix length doesn't match our start
        // key. If we want to use it, we need to set the length to (
        // iterator_opts.set_prefix_same_as_start(true);
        iterator_opts.set_async_io(true);
        // Do not remove this!
        iterator_opts.set_total_order_seek(true);
        // this is not the place to be concerned about corruption, we favor speed
        // over safety for this particular use-case.
        iterator_opts.set_verify_checksums(false);

        // we know how big the prefix is
        let mut key_buf = [0u8; ActiveKey::by_partition_prefix_len()];
        // serialize prefix bytes
        crate::keys::TableKeyPrefix::serialize_to(
            &ActiveKey::builder().partition_key(*self.partition().key_range.start()),
            &mut key_buf.as_mut(),
        );

        // setting iterator bounds.
        iterator_opts.set_iterate_lower_bound(&key_buf);

        // the end prefix is one byte beyond the max partition key on this key kind prefix.
        // just sanity
        key_buf.fill(0);
        crate::keys::TableKeyPrefix::serialize_to(
            &ActiveKey::builder().partition_key(*self.partition().key_range.end()),
            &mut key_buf.as_mut(),
        );
        let success = convert_to_upper_bound(&mut key_buf);
        debug_assert!(success);
        iterator_opts.set_iterate_upper_bound(key_buf);

        let rocksdb = self.rocksdb().inner().as_raw_db();

        let cf = self.table_cf_handle(crate::TableKind::VQueue);

        let mut it = rocksdb.raw_iterator_cf_opt(cf, iterator_opts);

        it.seek_to_first();

        let mut meta_keys_bytes_buf =
            BytesMut::with_capacity(BATCH_SIZE * MetaKey::serialized_length_fixed());
        // read items, and every 1000 we batch them up and perform a multi-get

        let mut meta_keys_bytes: Vec<BytesMut> = Vec::with_capacity(BATCH_SIZE);
        let mut queue_ids: Vec<VQueueId> = Vec::with_capacity(BATCH_SIZE);
        let mut end = false;

        while !end {
            match it.key() {
                Some(mut key) => {
                    let meta_key_bytes = {
                        let meta_key = MetaKey::from(ActiveKey::deserialize_from(&mut key)?);
                        TableKey::serialize_to(&meta_key, &mut meta_keys_bytes_buf);
                        queue_ids.push(VQueueId::from(meta_key));
                        meta_keys_bytes_buf.split()
                    };
                    meta_keys_bytes.push(meta_key_bytes);
                    it.next();
                }
                None => {
                    it.status()
                        .context("failed to scan active vqueues")
                        .map_err(StorageError::Generic)?;
                    end = true;
                }
            }

            // every 1000, we perform a multi-get to fetch the vqueues from rocksdb.
            if meta_keys_bytes.len() == BATCH_SIZE || (end && !meta_keys_bytes.is_empty()) {
                let mut readopts = ReadOptions::default();
                readopts.set_async_io(true);
                let results =
                    rocksdb.batched_multi_get_cf_opt(cf, &meta_keys_bytes, true, &readopts);
                meta_keys_bytes.clear();

                for (queue_id, result) in queue_ids.drain(..).zip(results) {
                    let result = result.context("failed to get active vqueue in multi-get")?;
                    let Some(meta) = result else {
                        // data integrity error, active vqueues must be present in meta
                        error!(
                            "Active vqueues must be present in meta. Active vqueue {queue_id:?} was not found in vqueue_meta index during the batched read"
                        );
                        return Err(StorageError::DataIntegrityError);
                    };
                    let meta = VQueueMeta::decode(&mut meta.as_ref())?;
                    on_item(queue_id, meta);
                }
            }
        }
        Ok(())
    }
}

impl WriteVQueueTable for PartitionStoreTransaction<'_> {
    fn update_vqueue(&mut self, qid: &VQueueId, updates: &VQueueMetaUpdates) {
        let key_buffer = MetaKey::from(*qid).to_bytes();
        let value_buf = {
            let value_buf = self.cleared_value_buffer_mut(updates.encoded_len());
            // unwrap is safe because we know the buffer is big enough.
            updates.encode(value_buf).unwrap();
            value_buf.split()
        };

        self.raw_merge_cf(KeyKind::VQueueMeta, &key_buffer, value_buf);
    }

    fn put_inbox_entry(
        &mut self,
        qid: &VQueueId,
        stage: Stage,
        card: EntryCard,
        entry: &InboxEntry,
    ) {
        let key_buffer = InboxKey {
            partition_key: qid.partition_key,
            parent: qid.parent,
            instance: qid.instance,
            stage,
            visible_at: card.visible_at,
            priority: card.priority,
            enqueued_at: card.enqueued_at,
            kind: card.kind,
            id: card.id,
        }
        .to_bytes();

        let value_buf = {
            let value_buf = self.cleared_value_buffer_mut(entry.encoded_len());
            // unwrap is safe because we know the buffer is big enough.
            entry.encode(value_buf).unwrap();
            value_buf.split()
        };

        self.raw_put_cf(KeyKind::VQueueInbox, key_buffer, value_buf)
    }

    fn delete_inbox_entry(&mut self, qid: &VQueueId, stage: Stage, card: EntryCard) {
        let key_buffer = InboxKey {
            partition_key: qid.partition_key,
            parent: qid.parent,
            instance: qid.instance,
            stage,
            visible_at: card.visible_at,
            priority: card.priority,
            enqueued_at: card.enqueued_at,
            kind: card.kind,
            id: card.id,
        }
        .to_bytes();

        self.raw_delete_cf(KeyKind::VQueueInbox, key_buffer)
    }

    async fn pop_inbox_entry(
        &mut self,
        qid: &VQueueId,
        stage: Stage,
        card: EntryCard,
    ) -> Result<Option<InboxEntry>, StorageError> {
        let key_buffer = InboxKey {
            partition_key: qid.partition_key,
            parent: qid.parent,
            instance: qid.instance,
            stage,
            visible_at: card.visible_at,
            priority: card.priority,
            enqueued_at: card.enqueued_at,
            kind: card.kind,
            id: card.id,
        }
        .to_bytes();

        let Some(raw_value) = self.get(InboxKey::TABLE, &key_buffer)? else {
            return Ok(None);
        };

        let entry = InboxEntry::decode(&mut raw_value.as_ref())?;
        drop(raw_value);

        // Only delete after successfully decoding the entry
        self.raw_delete_cf(KeyKind::VQueueInbox, key_buffer);
        Ok(Some(entry))
    }

    fn mark_queue_as_active(&mut self, qid: &restate_types::vqueue::VQueueId) {
        let mut key_buffer = [0u8; ActiveKey::serialized_length_fixed()];
        ActiveKey {
            partition_key: qid.partition_key,
            parent: qid.parent,
            instance: qid.instance,
        }
        .serialize_to(&mut key_buffer.as_mut());
        self.raw_put_cf(KeyKind::VQueueActive, &key_buffer, []);
    }

    fn mark_queue_as_empty(&mut self, qid: &restate_types::vqueue::VQueueId) {
        let mut key_buffer = [0u8; ActiveKey::serialized_length_fixed()];
        ActiveKey {
            partition_key: qid.partition_key,
            parent: qid.parent,
            instance: qid.instance,
        }
        .serialize_to(&mut key_buffer.as_mut());
        self.raw_delete_cf(KeyKind::VQueueActive, &key_buffer);
    }
}

impl ReadVQueueTable for PartitionStoreTransaction<'_> {
    async fn get_vqueue(&mut self, qid: &VQueueId) -> Result<Option<VQueueMeta>, StorageError> {
        let mut key_buffer = [0u8; MetaKey::serialized_length_fixed()];
        // MetaKey is fixed size, every time we overwrite the same fixed key_buffer
        MetaKey::from(*qid).serialize_to(&mut key_buffer.as_mut());
        let Some(raw_value) = self.get(MetaKey::TABLE, key_buffer)? else {
            return Ok(None);
        };

        Ok(Some(VQueueMeta::decode(&mut raw_value.as_ref())?))
    }

    async fn get_inbox_entry(
        &mut self,
        qid: &VQueueId,
        stage: Stage,
        card: EntryCard,
    ) -> Result<Option<InboxEntry>, StorageError> {
        let key_buffer = InboxKey {
            partition_key: qid.partition_key,
            parent: qid.parent,
            instance: qid.instance,
            stage,
            visible_at: card.visible_at,
            priority: card.priority,
            enqueued_at: card.enqueued_at,
            kind: card.kind,
            id: card.id,
        }
        .to_bytes();

        let Some(raw_value) = self.get(InboxKey::TABLE, &key_buffer)? else {
            return Ok(None);
        };

        Ok(Some(InboxEntry::decode(&mut raw_value.as_ref())?))
    }
}

// Optimized for modern CPU branch predictors
#[inline]
fn convert_to_upper_bound(bytes: &mut [u8]) -> bool {
    for b in bytes.iter_mut().rev() {
        let x = *b;
        if x != 0xFF {
            *b = x.wrapping_add(1); // safe: we just checked != 0xFF
            return true;
        }
        *b = 0;
    }
    false
}

// ## Safety
// The iterator is guaranteed to be dropped before the database is dropped, we hold to the
// PartitionDb in this struct for as long as the iterator is alive.
unsafe fn ignore_iterator_lifetime<'a>(
    iter: DBRawIteratorWithThreadMode<'a, rocksdb::DB>,
) -> DBRawIteratorWithThreadMode<'static, rocksdb::DB> {
    unsafe {
        std::mem::transmute::<
            DBRawIteratorWithThreadMode<'a, rocksdb::DB>,
            DBRawIteratorWithThreadMode<'static, rocksdb::DB>,
        >(iter)
    }
}
