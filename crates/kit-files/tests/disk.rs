//! What only the store on a disk has.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed test should panic"
)]

mod common;

use std::fs;
use std::path::Path;
use std::time::Duration;

use bytes::Bytes;
use common::Folder;
use futures_util::{StreamExt, stream};
use kit_files::{DiskStore, FileKey, FileStore, StoreError, body_of};

fn key(k: &str) -> FileKey {
    FileKey::new(k).unwrap()
}

fn arriving(folder: &Folder) -> usize {
    fs::read_dir(folder.path().join(".arriving"))
        .unwrap()
        .count()
}

#[tokio::test]
async fn nothing_is_left_of_a_file_that_did_not_arrive() {
    let folder = Folder::new();
    let store = DiskStore::open(folder.path()).await.unwrap();
    let endless = || Box::pin(stream::repeat_with(|| Ok(Bytes::from(vec![7_u8; 100_000]))));
    let large = store.put(&key("a/b"), endless(), 1_000_000).await;
    assert!(matches!(large, Err(StoreError::TooLarge)));
    // The one who uploads goes away, and the request is dropped.
    let started = Box::pin(stream::iter([Ok(Bytes::from("x"))]).chain(stream::pending()));
    let k = key("a/b");
    let put = store.put(&k, started, 10);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), put)
            .await
            .is_err()
    );
    assert_eq!(arriving(&folder), 0);
    store.put(&key("c"), body_of("x"), 1).await.unwrap();
    let again = store.put(&key("c"), body_of("x"), 1).await;
    assert!(matches!(again, Err(StoreError::Exists)));
    assert_eq!(arriving(&folder), 0);
    assert!(!folder.path().join("a~").exists());
}

#[tokio::test]
async fn a_large_file_goes_through_in_pieces() {
    let folder = Folder::new();
    let store = DiskStore::open(folder.path().join("made/on/the/way"))
        .await
        .unwrap();
    let piece = |n: u8| Ok(Bytes::from(vec![n; 300_001]));
    let body = Box::pin(stream::iter((0..20).map(piece)));
    let stored = store.put(&key("big"), body, 10_000_000).await.unwrap();
    assert_eq!(stored.size, 20 * 300_001);
    assert_eq!(
        fs::metadata(store.path(&key("big"))).unwrap().len(),
        stored.size
    );
    let mut body = store.get(&key("big"), None).await.unwrap().unwrap();
    let mut at = 0_u64;
    while let Some(chunk) = body.stream.next().await {
        for b in chunk.unwrap() {
            assert_eq!(u64::from(b), at / 300_001);
            at += 1;
        }
    }
    assert_eq!(at, stored.size);
}

#[cfg(unix)]
#[tokio::test]
async fn only_this_user_can_read_the_files() {
    use std::os::unix::fs::PermissionsExt;
    let folder = Folder::new();
    let store = DiskStore::open(folder.path().join("store")).await.unwrap();
    store.put(&key("a/b"), body_of("x"), 1).await.unwrap();
    let mode = |p: &str| {
        fs::metadata(folder.path().join(p))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode("store"), 0o700);
    assert_eq!(mode("store/.arriving"), 0o700);
    assert_eq!(mode("store/a~"), 0o700);
    assert_eq!(mode("store/a~/b"), 0o600);
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_is_not_followed() {
    use std::os::unix::fs::symlink;
    async fn refused(store: &DiskStore, k: &str) {
        let k = key(k);
        assert!(matches!(
            store.get(&k, None).await,
            Err(StoreError::Backend(_))
        ));
        assert!(matches!(store.size(&k).await, Err(StoreError::Backend(_))));
        assert!(matches!(
            store.delete(&k).await,
            Err(StoreError::Backend(_))
        ));
    }
    let (folder, outside) = (Folder::new(), Folder::new());
    let store = DiskStore::open(folder.path()).await.unwrap();
    let secret = outside.path().join("secret");
    fs::write(&secret, "s").unwrap();
    let link = |to: &Path, name: &str| symlink(to, folder.path().join(name)).unwrap();
    link(&secret, "file");
    link(outside.path(), "dir~");
    refused(&store, "file").await;
    refused(&store, "dir/secret").await;
    let put = store.put(&key("dir/new"), body_of("x"), 1).await;
    assert!(matches!(put, Err(StoreError::Backend(_))));
    let put = store.put(&key("file"), body_of("x"), 1).await;
    assert!(matches!(put, Err(StoreError::Backend(_))));
    assert_eq!(fs::read_to_string(&secret).unwrap(), "s");
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
    // The directory itself may be behind a link: the owner of the server has put it there.
    link(outside.path(), "root");
    let behind = DiskStore::open(folder.path().join("root")).await.unwrap();
    assert_eq!(behind.size(&key("secret")).await.unwrap(), Some(1));
}

#[tokio::test]
async fn leftovers_of_a_crash_are_removed_when_they_are_old() {
    let folder = Folder::new();
    let store = DiskStore::open(folder.path()).await.unwrap();
    let left = folder.path().join(".arriving/left");
    fs::write(&left, "half").unwrap();
    store.put(&key("whole"), body_of("x"), 1).await.unwrap();
    assert_eq!(
        store
            .remove_leftovers(Duration::from_secs(3600))
            .await
            .unwrap(),
        0
    );
    let hours_ago = std::time::SystemTime::now() - Duration::from_secs(7200);
    fs::File::options()
        .write(true)
        .open(&left)
        .unwrap()
        .set_modified(hours_ago)
        .unwrap();
    // As the clean-up of an app calls it, which knows only the trait.
    let any: &dyn FileStore = &store;
    assert_eq!(
        any.remove_leftovers(Duration::from_secs(3600))
            .await
            .unwrap(),
        1
    );
    assert_eq!(arriving(&folder), 0);
    assert_eq!(store.size(&key("whole")).await.unwrap(), Some(1));
}

/// Whatever moment the request is dropped at, also while the file is being made.
#[tokio::test]
async fn a_put_that_is_dropped_early_leaves_nothing() {
    let folder = Folder::new();
    let store = DiskStore::open(folder.path()).await.unwrap();
    let k = key("a");
    for round in 0..200_u64 {
        let mut put = store.put(&k, Box::pin(stream::pending()), 10);
        // The first step asks whether the key is taken, the second makes the file.
        for pause in [1000, round * 2] {
            assert!(
                futures_util::future::poll_immediate(&mut put)
                    .await
                    .is_none()
            );
            std::thread::sleep(Duration::from_micros(pause));
        }
    }
    // What was on its way on another thread needs a moment.
    for _ in 0..100 {
        if arriving(&folder) == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{} files left", arriving(&folder));
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_in_place_of_the_arriving_files_is_refused() {
    let (folder, outside) = (Folder::new(), Folder::new());
    let store = DiskStore::open(folder.path()).await.unwrap();
    fs::remove_dir(folder.path().join(".arriving")).unwrap();
    std::os::unix::fs::symlink(outside.path(), folder.path().join(".arriving")).unwrap();
    fs::write(outside.path().join("mine"), "x").unwrap();
    assert!(store.remove_leftovers(Duration::ZERO).await.is_err());
    assert!(DiskStore::open(folder.path()).await.is_err());
    let put = store.put(&key("a"), body_of("x"), 1).await;
    assert!(matches!(put, Err(StoreError::Backend(_))));
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
    assert!(outside.path().join("mine").exists());
}

#[tokio::test]
async fn put_and_delete_at_the_same_time_leave_a_whole_file_or_none() {
    let folder = Folder::new();
    let store = DiskStore::open(folder.path()).await.unwrap();
    for round in 0..50 {
        let k = key(&format!("d/{round}"));
        let (put, delete) = tokio::join!(store.put(&k, body_of("whole"), 5), store.delete(&k));
        put.unwrap();
        delete.unwrap();
        if let Some(body) = store.get(&k, None).await.unwrap() {
            assert_eq!(body.read(5).await.unwrap(), "whole");
        }
    }
}

/// A directory that can be written but not read takes the name of a file, and cannot be brought to the disk.
#[cfg(unix)]
#[tokio::test]
async fn a_name_that_may_not_survive_a_power_cut_is_an_error() {
    use std::os::unix::fs::PermissionsExt;
    let folder = Folder::new();
    let store = DiskStore::open(folder.path()).await.unwrap();
    store.put(&key("d/old"), body_of("x"), 1).await.unwrap();
    let directory = folder.path().join("d~");
    let mode = |mode| fs::set_permissions(&directory, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o300);
    if fs::File::open(&directory).is_ok() {
        // Nothing is forbidden to root.
        return;
    }
    let put = store.put(&key("d/new"), body_of("x"), 1).await;
    assert!(matches!(put, Err(StoreError::Backend(_))));
    assert_eq!(store.size(&key("d/new")).await.unwrap(), None);
    assert_eq!(arriving(&folder), 0);
    // The second time the file is gone, but nobody has made sure of it yet.
    for _ in 0..2 {
        let deleted = store.delete(&key("d/old")).await;
        assert!(matches!(deleted, Err(StoreError::Backend(_))));
    }
    mode(0o700);
    store.delete(&key("d/old")).await.unwrap();
    store.put(&key("d/new"), body_of("x"), 1).await.unwrap();
}
