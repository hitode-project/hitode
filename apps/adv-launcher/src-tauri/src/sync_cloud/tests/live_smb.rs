//! Run only against a local share chosen for this test. Never read existing saves.
use super::*;
use std::sync::Barrier;

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("remove temporary SMB repository");
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-21
#[test]
#[ignore = "supply a writable localhost SMB share name on stdin"]
fn windows_share_round_trip_and_concurrent_replacement() {
    let mut share = String::new();
    std::io::stdin().read_line(&mut share).unwrap();
    let share = share.trim();
    assert!(!share.is_empty() && !share.contains(['/', '\\', ':']) && !matches!(share, "." | ".."));
    let folder = new_random_id("hitode_test");
    let dir = PathBuf::from(format!(r"\\localhost\{share}")).join(&folder);
    fs::create_dir(&dir).expect("create a new, private test directory on the local share");
    let scratch = Scratch(dir);
    let one = TestCloudDevice::new("smb_one", "Phone", "v780");
    let two = TestCloudDevice::new("smb_two", "Windows", "v780");
    for device in [&one, &two] {
        let mut input = files::input(&scratch.0);
        input.backend = CloudBackendConfig::Smb {
            server: "localhost".into(),
            share: share.into(),
            folder: folder.clone(),
            username: String::new(),
        };
        configure_cloud(&device.data_dir, input).unwrap();
    }
    one.write_save("slot.sav", b"origin");
    files::run(&one).unwrap();
    files::run(&two).unwrap();
    assert_eq!(two.read_save("slot.sav"), b"origin");
    two.write_save("slot.sav", b"later");
    files::run(&two).unwrap();
    files::run(&one).unwrap();
    assert_eq!(one.read_save("slot.sav"), b"later");

    let open = || smb::SmbStore::new("localhost", share, &folder, "", "", "smb-fixture").unwrap();
    const HEAD: &str = "devices/conditional_fixture/heads.json";
    let old = open().put(HEAD, b"version", "").unwrap().unwrap();
    let barrier = Barrier::new(8);
    std::thread::scope(|scope| {
        let jobs: Vec<_> = (0u8..8)
            .map(|i| {
                let start = &barrier;
                let store = open();
                let expected = Condition::Tag(&old);
                scope.spawn(move || {
                    start.wait();
                    store.put_if(HEAD, &[i], "", expected).unwrap()
                })
            })
            .collect();
        let replies: Vec<_> = jobs.into_iter().map(|j| j.join().unwrap()).collect();
        assert_eq!(
            replies
                .iter()
                .filter(|r| matches!(r, ConditionalPut::Written(_)))
                .count(),
            1
        );
        assert_eq!(
            replies
                .iter()
                .filter(|r| matches!(r, ConditionalPut::PreconditionFailed))
                .count(),
            7
        );
    });
    let path = scratch.0.clone();
    drop(scratch);
    assert!(!path.exists());
}
