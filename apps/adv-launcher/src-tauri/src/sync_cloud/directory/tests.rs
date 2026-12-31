use super::*;
use std::fs;
use std::sync::Barrier;

struct Root(std::path::PathBuf);

impl Root {
    fn new() -> Self {
        let path = std::env::temp_dir().join(temporary().unwrap());
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn open(&self) -> DirectoryStore {
        DirectoryStore::new(&self.0, "test").unwrap()
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const HEAD: &str = "devices/dev_1/heads.json";

// spec: HOST-SAVE-8, HOST-SAVE-10
#[test]
fn probes_are_read_only_and_head_tags_compare_the_whole_object() {
    let root = Root::new();
    let store = root.open();
    store.probe_auth_readonly().unwrap();
    assert!(!store.exists("repo.json").unwrap());
    assert!(store.list_child_dirs(DEVICES).unwrap().is_empty());
    assert_eq!(fs::read_dir(&root.0).unwrap().count(), 0);
    let etag = store.put(HEAD, b"one", "").unwrap().unwrap();
    assert!(matches!(
        store.get(HEAD, Some(&etag), 3),
        Ok(ObjectGet::NotModified)
    ));
    assert!(store.get(HEAD, None, 2).is_err());
    assert!(matches!(
        store.put_if(HEAD, b"two", "", Condition::Tag(&etag)),
        Ok(ConditionalPut::Written(_))
    ));
    assert!(matches!(
        store.put_if(HEAD, b"old", "", Condition::Tag(&etag)),
        Ok(ConditionalPut::PreconditionFailed)
    ));
    assert_eq!(store.list_child_dirs(DEVICES).unwrap(), ["dev_1"]);
    // Uncommitted files and leftover lock names must not hide a durable head.
    fs::write(root.0.join("devices/dev_1/.partial.tmp"), b"bad").unwrap();
    drop(store);
    assert!(
        matches!(root.open().get(HEAD, Some(&etag), 3), Ok(ObjectGet::Found {bytes, ..}) if bytes == b"two")
    );
}

// spec: HOST-SAVE-10, HOST-SAVE-11
#[test]
fn independent_clients_cannot_both_replace_the_same_version() {
    let root = Root::new();
    let old = root.open().put(HEAD, b"old", "").unwrap().unwrap();
    for (key, condition) in [
        ("repo.json", Condition::Absent),
        (HEAD, Condition::Tag(&old)),
    ] {
        let barrier = Barrier::new(8);
        let winners = std::thread::scope(|scope| {
            let clients: Vec<_> = (0..8)
                .map(|index| {
                    let store = root.open();
                    let start = &barrier;
                    scope.spawn(move || {
                        start.wait();
                        matches!(
                            store.put_if(key, &[index], "", condition).unwrap(),
                            ConditionalPut::Written(_)
                        )
                    })
                })
                .collect();
            clients
                .into_iter()
                .map(|j| j.join().unwrap())
                .filter(|&ok| ok)
                .count()
        });
        assert_eq!(winners, 1);
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-10
#[test]
fn only_regular_unlinked_objects_inside_the_repository_are_served() {
    let root = Root::new();
    let store = root.open();
    for bad in [
        "",
        "foo",
        "../repo.json",
        "/repo.json",
        "revs/NUL.json",
        "devices/../heads.json",
        "devices/COM1/heads.json",
        "blobs/cc/a",
        "revs/../../file.json",
        "revs/id.json:data",
        "devices/a\\b/heads.json",
    ] {
        assert!(store.put(bad, b"write", "").is_err(), "{bad}");
        assert!(store.get(bad, None, 16).is_err(), "{bad}");
    }
    assert!(store.list_child_dirs("../").is_err());
    let other = Root::new();
    let original = other.0.join("unrelated");
    fs::write(&original, b"private").unwrap();
    let link = root.0.join("repo.json");
    match fs::hard_link(&original, &link) {
        Ok(()) => {}
        // Android's shell policy can deny creating hard links even between
        // two test files. Still exercise rejection of a linked leaf there.
        #[cfg(target_os = "android")]
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            std::os::unix::fs::symlink(&original, &link).unwrap();
        }
        Err(e) => panic!("creating hard link fixture: {e}"),
    }
    assert!(store.get("repo.json", None, 16).is_err());
    assert!(store.put("repo.json", b"write", "").is_err());
    assert_eq!(fs::read(original).unwrap(), b"private");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&other.0, root.0.join("devices")).unwrap();
        assert!(store.get(HEAD, None, 16).is_err());
        assert!(store.put(HEAD, b"write", "").is_err());
        assert!(!other.0.join("dev_1").exists());
    }
}
