//! Exercise the disposable tools/nas gateway, never a player's repository.
//! Pipe its generated test secret on the first line, then its test CA in PEM.
//! Only this client trusts that CA. The fixture must cover 127.0.0.1.
use super::*;

fn race_writers(store: &S3Store, key: &str, condition: Condition<'_>) {
    let start = std::sync::Barrier::new(8);
    let mut winner = None;
    thread::scope(|scope| {
        let writers: Vec<_> = (0..8u8)
            .map(|id| {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    let result = store
                        .put_if(key, &[id], "application/octet-stream", condition)
                        .unwrap();
                    (id, result)
                })
            })
            .collect();
        for writer in writers {
            match writer.join().unwrap() {
                (id, ConditionalPut::Written(_)) => assert!(winner.replace(id).is_none()),
                (_, ConditionalPut::PreconditionFailed) => {}
                (_, ConditionalPut::Unsupported) => panic!("NAS lacks conditional writes"),
            }
        }
    });
    let expected = winner.expect("one writer should succeed");
    assert!(matches!(
        store.get(key, None, 64).unwrap(),
        ObjectGet::Found { bytes, .. } if bytes == [expected]
    ));
}

fn check_object_store(store: &S3Store) {
    const KEY: &str = "devices/test/heads.json";
    const MIME: &str = "application/octet-stream";
    store.probe_auth_readonly().unwrap();
    assert!(!store.exists(KEY).unwrap());
    let ConditionalPut::Written(Some(tag)) = store
        .put_if(KEY, b"first", MIME, Condition::Absent)
        .unwrap()
    else {
        panic!("conditional create did not return an ETag")
    };
    assert!(store.exists(KEY).unwrap());
    assert_eq!(store.list_child_dirs("devices").unwrap(), ["test"]);
    assert!(matches!(
        store.get(KEY, Some(&tag), 64).unwrap(),
        ObjectGet::NotModified
    ));
    assert!(matches!(
        store
            .put_if(KEY, b"duplicate", MIME, Condition::Absent)
            .unwrap(),
        ConditionalPut::PreconditionFailed
    ));
    assert!(matches!(
        store
            .put_if(KEY, b"second", MIME, Condition::Tag(&tag))
            .unwrap(),
        ConditionalPut::Written(_)
    ));
    assert!(matches!(
        store
            .put_if(KEY, b"stale", MIME, Condition::Tag(&tag))
            .unwrap(),
        ConditionalPut::PreconditionFailed
    ));
    assert!(matches!(
        store.get(KEY, None, 64).unwrap(),
        ObjectGet::Found { bytes, .. } if bytes == b"second"
    ));
    let denied = store
        .signed_send(
            Method::DELETE,
            &store.full_object_key(KEY),
            &[],
            &[],
            Vec::new(),
        )
        .unwrap();
    assert_eq!(denied.status().as_u16(), 403);
    race_writers(store, "devices/new/heads.json", Condition::Absent);
    let tag = store.put(KEY, b"baseline", MIME).unwrap().unwrap();
    race_writers(store, KEY, Condition::Tag(&tag));
}

// spec: HOST-SAVE-8, HOST-SAVE-10, HOST-SAVE-11
#[test]
#[ignore = "requires a disposable local TLS NAS on port 7443 and a piped test secret and CA"]
fn nas_conditional_writes_and_encrypted_relay() {
    let mut secret = Zeroizing::new(String::new());
    io::stdin().read_line(&mut secret).unwrap();
    let mut pem = Vec::new();
    io::stdin().read_to_end(&mut pem).unwrap();
    let ca = reqwest::Certificate::from_pem(&pem).unwrap();
    let root = new_random_id("nas_test");
    let open = |prefix: &str| {
        let mut store = S3Store::new(
            "https://127.0.0.1:7443",
            "us-east-1",
            "hitode-saves",
            &format!("{root}/{prefix}"),
            "hitode-player",
            secret.trim(),
            true,
            false,
            Duration::from_secs(2),
            Duration::from_secs(5),
        )
        .unwrap();
        store.client = Client::builder()
            .tls_certs_only([ca.clone()])
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        store
    };
    check_object_store(&open("conditions"));

    let sync = |device: &TestCloudDevice| {
        let transport = RepositoryTransport::new(
            Box::new(open("repository")),
            None,
            None,
            true,
            Some("synthetic repository fixture".into()),
        )
        .with_test_kdf_iterations(MIN_ARGON2_ITERATIONS);
        save_sync::sync_game_core(
            &device.game,
            &device.roots(),
            &NoopRegistryIo,
            &transport,
            &|| false,
        )
        .unwrap();
        assert!(
            transport
                .ensure_existing_repo()
                .unwrap()
                .encryption
                .is_some()
        );
    };
    let a = TestCloudDevice::new("nas_a", "Phone", "v711");
    let b = TestCloudDevice::new("nas_b", "Tablet", "v711");
    a.write_save("slot.sav", b"chapter 1");
    sync(&a);
    sync(&b);
    assert_eq!(b.read_save("slot.sav"), b"chapter 1");
    b.write_save("slot.sav", b"chapter 2");
    sync(&b);
    sync(&a);
    assert_eq!(a.read_save("slot.sav"), b"chapter 2");
}
