//! What every store does, checked on all of them.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

mod common;

use std::io;

use bytes::Bytes;
use common::Folder;
use futures_util::stream;
use kit_files::{
    ByteRange, ByteStream, DiskStore, FileBody, FileKey, FileStore, MemoryStore, StoreError,
    Stored, body_of,
};

fn key(k: &str) -> FileKey {
    FileKey::new(k).unwrap()
}

fn chunks(items: Vec<io::Result<Bytes>>) -> ByteStream {
    Box::pin(stream::iter(items))
}

async fn content(store: &dyn FileStore, k: &str, range: Option<(u64, u64)>) -> Option<Bytes> {
    let range = range.map(|(start, end)| ByteRange { start, end });
    let body = store.get(&key(k), range).await.unwrap()?;
    Some(body.read(1 << 20).await.unwrap())
}

async fn on_all(test: impl AsyncFn(&dyn FileStore)) {
    test(&MemoryStore::new()).await;
    let folder = Folder::new();
    test(&DiskStore::open(folder.path()).await.unwrap()).await;
}

#[tokio::test]
async fn a_file_comes_back_as_it_was() {
    on_all(async |store| {
        let body = chunks(vec![Ok("ab".into()), Ok(Bytes::new()), Ok("c".into())]);
        let stored = store.put(&key("x/y/one.txt"), body, 3).await.unwrap();
        assert_eq!(stored.size, 3);
        let hex: String = stored.sha256.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(store.size(&key("x/y/one.txt")).await.unwrap(), Some(3));
        assert_eq!(content(store, "x/y/one.txt", None).await.unwrap(), "abc");
        store.put(&key("empty"), body_of(""), 0).await.unwrap();
        assert_eq!(content(store, "empty", None).await.unwrap(), "");
    })
    .await;
}

#[tokio::test]
async fn a_part_is_read() {
    on_all(async |store| {
        store
            .put(&key("a"), body_of("0123456789"), 10)
            .await
            .unwrap();
        for (range, want) in [
            ((0, 0), "0"),
            ((3, 5), "345"),
            ((8, 99), "89"),
            ((0, u64::MAX), "0123456789"),
        ] {
            assert_eq!(content(store, "a", Some(range)).await.unwrap(), want);
        }
        let whole = store
            .get(&key("a"), Some(ByteRange { start: 1, end: 1 }))
            .await;
        assert_eq!(whole.unwrap().unwrap().size, 10);
        for (start, end) in [(10, 12), (5, 4)] {
            let part = store.get(&key("a"), Some(ByteRange { start, end })).await;
            assert!(matches!(part, Err(StoreError::NoSuchPart)), "{start}-{end}");
        }
        assert!(matches!(
            store
                .get(&key("a"), None)
                .await
                .unwrap()
                .unwrap()
                .read(9)
                .await,
            Err(StoreError::TooLarge)
        ));
    })
    .await;
}

#[tokio::test]
async fn what_is_not_there_is_none_and_counts_as_deleted() {
    on_all(async |store| {
        store.put(&key("dir/file"), body_of("x"), 9).await.unwrap();
        for k in ["none", "dir", "dir/none", "dir/file/below"] {
            assert_eq!(store.size(&key(k)).await.unwrap(), None, "{k}");
            assert!(store.get(&key(k), None).await.unwrap().is_none(), "{k}");
            store.delete(&key(k)).await.unwrap();
        }
        assert_eq!(content(store, "dir/file", None).await.unwrap(), "x");
        store.delete(&key("dir/file")).await.unwrap();
        assert_eq!(store.size(&key("dir/file")).await.unwrap(), None);
        // The key is free again.
        store.put(&key("dir/file"), body_of("y"), 9).await.unwrap();
        assert_eq!(content(store, "dir/file", None).await.unwrap(), "y");
    })
    .await;
}

#[tokio::test]
async fn a_key_can_go_on_where_another_ends() {
    on_all(async |store| {
        for k in ["a", "a/b", "a/b/c", "x/y", "x"] {
            store.put(&key(k), body_of(k), 9).await.unwrap();
        }
        store.delete(&key("a/b")).await.unwrap();
        assert_eq!(store.size(&key("a/b")).await.unwrap(), None);
        for k in ["a", "a/b/c", "x/y", "x"] {
            assert_eq!(content(store, k, None).await.unwrap(), k);
        }
    })
    .await;
}

#[tokio::test]
async fn what_is_being_read_survives_its_deletion() {
    on_all(async |store| {
        let bytes = vec![5_u8; 700_000];
        store
            .put(&key("a"), body_of(bytes.clone()), 1 << 20)
            .await
            .unwrap();
        let open = store.get(&key("a"), None).await.unwrap().unwrap();
        store.delete(&key("a")).await.unwrap();
        assert_eq!(open.read(1 << 20).await.unwrap(), bytes);
    })
    .await;
}

#[tokio::test]
async fn a_key_that_is_taken_is_refused_before_the_body_is_read() {
    on_all(async |store| {
        store.put(&key("a"), body_of("x"), 9).await.unwrap();
        let again = store.put(&key("a"), Box::pin(stream::pending()), 9).await;
        assert!(matches!(again, Err(StoreError::Exists)));
    })
    .await;
}

/// A store of a host: everything it needs is public.
struct Full;

#[async_trait::async_trait]
impl FileStore for Full {
    async fn put(
        &self,
        _: &FileKey,
        body: ByteStream,
        max_bytes: u64,
    ) -> Result<Stored, StoreError> {
        let max = usize::try_from(max_bytes).unwrap();
        let bytes = FileBody::new(0, body).read(max).await?;
        Ok(Stored::new(bytes.len() as u64, [0; 32]))
    }
    async fn get(&self, _: &FileKey, _: Option<ByteRange>) -> Result<Option<FileBody>, StoreError> {
        Ok(Some(FileBody::new(1, body_of("x"))))
    }
    async fn size(&self, _: &FileKey) -> Result<Option<u64>, StoreError> {
        Err(StoreError::Backend(io::Error::other("far away")))
    }
    async fn delete(&self, _: &FileKey) -> Result<(), StoreError> {
        Ok(())
    }
}

#[tokio::test]
async fn a_host_can_write_a_store() {
    let store: Box<dyn FileStore> = Box::new(Full);
    assert_eq!(
        store.put(&key("a"), body_of("xy"), 2).await.unwrap().size,
        2
    );
    assert_eq!(content(&*store, "a", None).await.unwrap(), "x");
    assert!(store.size(&key("a")).await.is_err());
}

#[tokio::test]
async fn a_file_is_never_overwritten() {
    on_all(async |store| {
        store.put(&key("a"), body_of("first"), 9).await.unwrap();
        let again = store.put(&key("a"), body_of("second"), 9).await;
        assert!(matches!(again, Err(StoreError::Exists)));
        assert_eq!(content(store, "a", None).await.unwrap(), "first");
        // At the same time one wins, and it is whole.
        let k = key("race");
        let puts = (0..8).map(|n| store.put(&k, body_of(n.to_string().repeat(5)), 9));
        let done = futures_util::future::join_all(puts).await;
        assert_eq!(done.iter().filter(|r| r.is_ok()).count(), 1);
        let winner = done.iter().position(Result::is_ok).unwrap();
        assert_eq!(
            content(store, "race", None).await.unwrap(),
            winner.to_string().repeat(5)
        );
    })
    .await;
}

#[tokio::test]
async fn a_source_that_fails_or_is_too_large_leaves_nothing() {
    on_all(async |store| {
        let cut = chunks(vec![Ok("abc".into()), Err(io::Error::other("gone"))]);
        let failed = store.put(&key("a"), cut, 99).await;
        assert!(matches!(failed, Err(StoreError::Source(_))));
        let large = chunks(vec![Ok("abc".into()), Ok("d".into())]);
        let failed = store.put(&key("a"), large, 3).await;
        assert!(matches!(failed, Err(StoreError::TooLarge)));
        assert_eq!(store.size(&key("a")).await.unwrap(), None);
        store.put(&key("a"), body_of("abc"), 3).await.unwrap();
    })
    .await;
}
