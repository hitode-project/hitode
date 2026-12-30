use super::*;

// spec: HOST-SAVE-22
#[test]
fn unreadable_primary_credentials_leave_other_status_available() {
    let d = TestCloudDevice::new("locked", "Host", "v902");
    let data = &d.data_dir;
    let a = d.root.join("primary");
    let b = d.root.join("extra");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    configure_cloud(data, input(&a)).unwrap();
    profiles::configure(data, None, input(&b)).unwrap();
    fs::write(cloud_secrets_path(data), b"{").unwrap();
    let status = get_cloud_status(data).unwrap();
    assert!(status.enabled && status.error.is_some());
    assert!(!status.has_passphrase && !status.has_password && !status.has_secret_key);
    let extra = profiles::list(data).unwrap().pop().unwrap();
    assert!(extra.error.is_none() && extra.status.has_passphrase);
    assert_eq!(fs::read(cloud_secrets_path(data)).unwrap(), b"{");
}

pub(in crate::sync_cloud) fn input(root: &Path) -> CloudConfigureInput {
    CloudConfigureInput {
        enabled: true,
        backend: CloudBackendConfig::Directory {
            path: root.to_string_lossy().into_owned(),
        },
        encrypt: true,
        auto_sync_on_launch: true,
        auto_sync_on_exit: true,
        webdav_password: None,
        s3_secret_access_key: None,
        passphrase: Some("synthetic repository fixture".into()),
        reuse_passphrase_from: None,
        clear_passphrase: false,
    }
}

pub(super) fn run(d: &TestCloudDevice) -> Result<GameSyncReport, String> {
    sync_game_over_cloud_with_activity(&d.game, &d.roots(), &NoopRegistryIo, &|| false, None, true)
}

// spec: HOST-SAVE-8, HOST-SAVE-10, HOST-SAVE-21
#[test]
fn encrypted_folder_survives_device_disconnect_and_refuses_a_replaced_repository() {
    let a = TestCloudDevice::new("dir_source", "Phone", "v133");
    let b = TestCloudDevice::new("dir_target", "Tablet", "v133");
    let path = a.root.join("shared");
    fs::create_dir(&path).unwrap();
    assert!(
        !test_cloud_connection(&a.data_dir, Some(input(&path)))
            .unwrap()
            .repo_existed
    );
    assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
    for d in [&a, &b] {
        configure_cloud(&d.data_dir, input(&path)).unwrap();
        assert!(export_cloud_bundle(&d.data_dir, None, None).is_err());
    }
    a.write_save("one.sav", b"first progress");
    run(&a).unwrap();
    assert!(
        get_cloud_status(&a.data_dir)
            .unwrap()
            .known_repo_id
            .is_some()
    );
    run(&b).unwrap();
    assert_eq!(b.read_save("one.sav"), b"first progress");
    b.write_save("one.sav", b"second progress");
    run(&b).unwrap();
    run(&a).unwrap();
    assert_eq!(a.read_save("one.sav"), b"second progress");
    fs::rename(&path, a.root.join("previous")).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(run(&a).is_err());
    assert!(!path.join("repo.json").exists());
    assert_eq!(a.read_save("one.sav"), b"second progress");
}

// spec: HOST-SAVE-21
#[test]
fn a_repository_path_cannot_escape_a_selected_share() {
    for path in ["../elsewhere", "a/../b", "a//b", "a\\b", "a:b"] {
        assert!(
            validate_and_normalize_backend(CloudBackendConfig::Smb {
                server: "host".into(),
                share: "saves".into(),
                folder: path.into(),
                username: String::new()
            })
            .is_err()
        );
    }
    assert!(
        validate_and_normalize_backend(CloudBackendConfig::Directory {
            path: "relative".into()
        })
        .is_err()
    );
}

// spec: HOST-SAVE-10, HOST-SAVE-22
#[test]
fn additional_slots_keep_legacy_settings_and_never_remove_repository_data() {
    let device = TestCloudDevice::new("slots", "Host", "v901");
    let data = &device.data_dir;
    let configure = |path: &Path| profiles::configure(data, None, input(path));
    let primary = device.root.join("primary");
    let extra = device.root.join("extra");
    fs::create_dir(&primary).unwrap();
    fs::create_dir(&extra).unwrap();
    assert!(configure(&extra).is_err());
    configure_cloud(data, input(&primary)).unwrap();
    let old = fs::read(cloud_config_path(data)).unwrap();
    assert!(configure(&primary).is_err());
    let mut invalid = input(&extra);
    invalid.passphrase = None;
    assert!(profiles::configure(data, None, invalid).is_err());
    assert!(profiles::list(data).unwrap().is_empty());
    configure(&extra).unwrap();
    assert!(configure(&extra).is_err());
    assert!(configure_cloud(data, input(&extra)).is_err());
    assert!(profiles::remove(data, "../invalid").is_err());
    assert_eq!(fs::read(cloud_config_path(data)).unwrap(), old);
    device.write_save("slot.sav", b"first");
    run(&device).unwrap();
    let slot = profiles::list(data).unwrap().pop().unwrap();
    assert!(slot.error.is_none());
    assert!(slot.status.known_repo_id.is_some());
    assert_ne!(
        slot.status.known_repo_id,
        get_cloud_status(data).unwrap().known_repo_id
    );
    let mut edit = input(&extra);
    edit.passphrase = None;
    profiles::configure(data, Some(&slot.id), edit).unwrap();
    assert!(profiles::configure(data, Some(&slot.id), input(&device.root)).is_err());
    for i in 0..6 {
        configure(&device.root.join(format!("extra_{i}"))).unwrap();
    }
    assert!(configure(&device.root.join("ninth")).is_err());
    for slot in profiles::list(data).unwrap() {
        profiles::remove(data, &slot.id).unwrap();
    }
    clear_cloud_config(data).unwrap();
    for dir in [primary, extra] {
        assert!(dir.join("repo.json").is_file());
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn offline_primary_does_not_starve_backups_or_acknowledge_partial_delivery() {
    use save_sync::ReportDisposition::{Confirmed, IncompleteRetryable};
    let desktop = TestCloudDevice::new("routes", "Desktop", "v902");
    let phone = TestCloudDevice::new("backup", "Phone", "v902");
    let tablet = TestCloudDevice::new("primary", "Tablet", "v902");
    let a = desktop.root.join("a");
    let b = desktop.root.join("b");
    let offline = desktop.root.join("offline");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    configure_cloud(&desktop.data_dir, input(&a)).unwrap();
    profiles::configure(&desktop.data_dir, None, input(&b)).unwrap();
    configure_cloud(&phone.data_dir, input(&b)).unwrap();
    configure_cloud(&tablet.data_dir, input(&a)).unwrap();
    desktop.write_save("slot.sav", b"start");
    assert_eq!(run(&desktop).unwrap().disposition(), Confirmed);
    fs::rename(&a, &offline).unwrap();
    desktop.write_save("slot.sav", b"offline");
    assert_eq!(run(&desktop).unwrap().disposition(), IncompleteRetryable);
    assert_eq!(list_pending_cloud(&desktop.data_dir).len(), 1);
    run(&phone).unwrap();
    assert_eq!(phone.read_save("slot.sav"), b"offline");
    phone.write_save("slot.sav", b"later");
    run(&phone).unwrap();
    assert_eq!(run(&desktop).unwrap().disposition(), IncompleteRetryable);
    assert_eq!(desktop.read_save("slot.sav"), b"later");
    assert_eq!(list_pending_cloud(&desktop.data_dir).len(), 1);
    fs::rename(&offline, &a).unwrap();
    assert_eq!(run(&desktop).unwrap().disposition(), Confirmed);
    assert!(list_pending_cloud(&desktop.data_dir).is_empty());
    run(&tablet).unwrap();
    assert_eq!(tablet.read_save("slot.sav"), b"later");
}

// spec: HOST-SAVE-8, HOST-SAVE-10, HOST-SAVE-22
#[test]
fn in_flight_replies_cannot_replace_a_pin_or_clear_a_later_delivery() {
    let dev = TestCloudDevice::new("flight", "Host", "v933");
    let data = &dev.data_dir;
    let a = dev.root.join("first");
    let b = dev.root.join("second");
    for dir in [&a, &b] {
        fs::create_dir(dir).unwrap();
    }
    configure_cloud(data, input(&a)).unwrap();
    let (dest, gen1) = mark_pending_cloud(data, &dev.game.id, "offline", None)
        .unwrap()
        .unwrap();
    let open = || {
        build_active_cloud_transport(data, Duration::from_secs(1), Duration::from_secs(3)).unwrap()
    };
    let old = open();
    let old_pin = old.primary().ensure_repo().unwrap().repo_id;
    assert!(record_known_repo_id(data, Some(&input(&a).backend), "other_repo").is_err());
    assert_eq!(load_cloud_config(data).known_repo_id, Some(old_pin));
    profiles::configure(data, None, input(&b)).unwrap();
    assert!(old.check_routes(data, &dest).is_err());
    let second = open();
    let slot = profiles::list(data).unwrap().remove(0);
    let slot_dir = profiles::directories(data).unwrap().remove(0);
    profiles::remove(data, &slot.id).unwrap();
    assert!(second.check_routes(data, &dest).is_err());
    touch_cloud_synced(&slot_dir, None);
    assert!(!cloud_config_path(&slot_dir).exists());
    confirm_pending_cloud(data, &dev.game.id, Some(&dest), Some(gen1));
    let (_, gen2) = mark_pending_cloud(data, &dev.game.id, "offline", None)
        .unwrap()
        .unwrap();
    assert!(gen2 > gen1);
    for stale in [0, gen1] {
        confirm_pending_cloud(data, &dev.game.id, Some(&dest), Some(stale));
        update_pending_cloud_for_gen(data, &dev.game.id, &dest, Some(stale), "conflict", None);
        assert_eq!(list_pending_cloud(data)[0].reason, "offline");
    }
    confirm_pending_cloud(data, &dev.game.id, Some(&dest), Some(gen2));
    assert!(list_pending_cloud(data).is_empty());
}

// spec: HOST-SAVE-8, HOST-SAVE-11, HOST-SAVE-22
#[test]
fn eight_stores_rejoin_after_partitioned_play_without_reviving_rejected_branches() {
    use save_sync::ReportDisposition::Confirmed;
    let host = TestCloudDevice::new("many_stores", "Desktop", "v952");
    let mut fleet = vec![];
    for n in 0..8 {
        let dir = host.root.join(format!("store_{n}"));
        fs::create_dir(&dir).unwrap();
        let device = TestCloudDevice::new(&format!("island_{n}"), "Phone", "v952");
        let config = || CloudConfigureInput {
            passphrase: Some(format!("separate fixture {n}")),
            ..input(&dir)
        };
        if n == 0 {
            configure_cloud(&host.data_dir, config()).unwrap();
        } else {
            profiles::configure(&host.data_dir, None, config()).unwrap();
        }
        configure_cloud(&device.data_dir, config()).unwrap();
        fleet.push(device);
    }
    host.write_save("slot.sav", b"base");
    assert_eq!(run(&host).unwrap().disposition(), Confirmed);
    for (n, device) in fleet.iter().enumerate() {
        assert_eq!(run(device).unwrap().disposition(), Confirmed);
        assert_eq!(device.read_save("slot.sav"), b"base");
        device.write_save("slot.sav", &[n as u8 + 1]);
        assert_eq!(run(device).unwrap().disposition(), Confirmed);
    }
    host.write_save("slot.sav", b"host");
    let current = || {
        let report = run(&host).unwrap();
        let [SetSyncOutcome::Conflict(c)] = report.outcomes.as_slice() else {
            panic!("expected a conflict, got {report:?}");
        };
        assert_eq!(host.read_save("slot.sav"), b"host");
        c.clone()
    };
    let conflict = current();
    assert_eq!(conflict.remote_branches.len(), 8);
    let group = build_active_cloud_transport(
        &host.data_dir,
        Duration::from_secs(2),
        Duration::from_secs(2),
    )
    .unwrap();
    // A ninth write arrives after the choice was displayed. It must prompt again.
    fleet[7].write_save("slot.sav", b"late");
    run(&fleet[7]).unwrap();
    let choose = |conflict| {
        group.resolve(|transport| {
            save_sync::resolve_conflict_core(
                &host.game,
                conflict,
                &ConflictResolution::KeepLocal,
                &host.roots(),
                &NoopRegistryIo,
                transport,
                &|| false,
            )
        })
    };
    // No branch was adjudicated by a dialog that omitted the late write.
    assert!(choose(&conflict).unwrap_err().contains("stale"));
    let late = current();
    assert_eq!(late.remote_branches.len(), 8);
    assert_ne!(late.observed_heads, conflict.observed_heads);
    assert!(
        late.remote_branches
            .iter()
            .any(|b| !conflict.remote_branches.contains(b))
    );
    choose(&late).unwrap();
    for _ in 0..2 {
        assert_eq!(run(&host).unwrap().disposition(), Confirmed);
        for device in fleet.iter().rev() {
            assert_eq!(run(device).unwrap().disposition(), Confirmed);
            assert_eq!(device.read_save("slot.sav"), b"host");
        }
        assert!(list_pending_cloud(&host.data_dir).is_empty());
    }
}

// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn a_pull_during_publication_requeues_destinations_already_visited() {
    use save_sync::ReportDisposition::{Confirmed, IncompleteRetryable};
    let host = TestCloudDevice::new("race", "Bridge", "v963");
    let early = TestCloudDevice::new("early", "Phone", "v963");
    let late = TestCloudDevice::new("late", "Tablet", "v963");
    let a = host.root.join("a");
    let b = host.root.join("b");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    configure_cloud(&host.data_dir, input(&a)).unwrap();
    profiles::configure(&host.data_dir, None, input(&b)).unwrap();
    configure_cloud(&early.data_dir, input(&a)).unwrap();
    configure_cloud(&late.data_dir, input(&b)).unwrap();
    host.write_save("slot.sav", b"base");
    assert_eq!(run(&host).unwrap().disposition(), Confirmed);
    run(&late).unwrap();
    let group = build_active_cloud_transport(
        &host.data_dir,
        Duration::from_secs(2),
        Duration::from_secs(3),
    )
    .unwrap();
    let (dest, generation) = mark_pending_cloud(&host.data_dir, &host.game.id, "offline", None)
        .unwrap()
        .unwrap();
    let mut published = 0;
    let report = group
        .sync_with(&host.data_dir, |transport| {
            if !transport.is_local_only() {
                if published == 1 {
                    late.write_save("slot.sav", b"late");
                    run(&late).unwrap();
                }
                published += 1;
            }
            save_sync::sync_game_core(
                &host.game,
                &host.roots(),
                &NoopRegistryIo,
                transport,
                &|| false,
            )
        })
        .unwrap();
    let disposition = settle_cloud_report(
        None,
        &host.data_dir,
        &host.game.id,
        &dest,
        Some(generation),
        &report,
    );
    assert_eq!(disposition, IncompleteRetryable);
    assert_eq!(list_pending_cloud(&host.data_dir).len(), 1);
    assert_eq!(host.read_save("slot.sav"), b"late");
    assert_eq!(run(&host).unwrap().disposition(), Confirmed);
    assert!(list_pending_cloud(&host.data_dir).is_empty());
    run(&early).unwrap();
    assert_eq!(early.read_save("slot.sav"), b"late");
}

pub(super) fn audit_open(dev: &TestCloudDevice) -> group::Group {
    build_active_cloud_transport(
        &dev.data_dir,
        Duration::from_secs(2),
        Duration::from_secs(3),
    )
    .unwrap()
}

pub(super) fn audit_heads(dev: &TestCloudDevice) -> save_sync::DeviceHeadsDoc {
    let group = audit_open(dev);
    let t = group.primary();
    t.ensure_repo().unwrap();
    let own = save_sync::load_or_create_device_identity(&dev.data_dir)
        .unwrap()
        .device_id;
    let HeadFetchResult::Fetched { doc, .. } = t.get_device_heads(&own, None).unwrap() else {
        panic!("no own head")
    };
    *doc
}

pub(super) mod deletion;
mod replicas;
mod stale;

const AUDIT_SLOT: &str = "slot.sav";
const AUDIT_VALUE: &[u8] = b"known valid progress";

fn audit_repository(dir: &Path, encrypted: bool) -> CloudConfigureInput {
    let mut config = input(dir);
    config.encrypt = encrypted;
    if !encrypted {
        config.passphrase = None;
    }
    config
}

pub(super) fn data_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for shard in fs::read_dir(dir.join("blobs")).unwrap() {
        let shard = shard.unwrap().path();
        if !shard.is_dir() {
            continue;
        }
        for f in fs::read_dir(shard).unwrap() {
            let file = f.unwrap().path();
            if file.is_file() && file.file_stem().unwrap().to_string_lossy().len() == 64 {
                files.push(file)
            }
        }
    }
    files
}

pub(super) fn audit_data_file(dir: &Path) -> PathBuf {
    let mut files = data_files(dir);
    assert_eq!(files.len(), 1);
    files.pop().unwrap()
}

pub(super) fn copy_slot(device: &TestCloudDevice, slot: &str, contents: &[u8]) {
    let source = device.root.join("manual.sav");
    fs::write(&source, contents).unwrap();
    let target = device.game_dir.join("savedata").join(slot);
    fs::copy(source, &target).unwrap();
    fs::File::options()
        .write(true)
        .open(target)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(946684800))
        .unwrap();
}

fn audit_live(d: &TestCloudDevice) -> Option<Vec<u8>> {
    fs::read(d.game_dir.join("savedata").join(AUDIT_SLOT)).ok()
}

mod cas;
mod integrity;
mod manual;
mod routes;

// spec: HOST-SAVE-10, HOST-SAVE-22
#[test]
fn probe_reports_every_slot_and_promotion_keeps_the_queue_and_pin() {
    let device = TestCloudDevice::new("promotion", "Host", "v902");
    let data = &device.data_dir;
    let primary = device.root.join("first");
    let extra = device.root.join("second");
    let last = device.root.join("last");
    for path in [&primary, &extra, &last] {
        fs::create_dir(path).unwrap();
    }
    configure_cloud(data, input(&primary)).unwrap();
    let mut settings = input(&extra);
    settings.passphrase = Some("second fixture".into());
    profiles::configure(data, None, settings).unwrap();
    profiles::configure(data, None, input(&last)).unwrap();
    device.write_save("slot.sav", b"new");
    run(&device).unwrap();
    let rows = profiles::list(data).unwrap();
    let next = &rows[0];
    assert!(next.status.known_repo_id.is_some());
    let mut replacement = input(&device.root.join("replacement"));
    fs::create_dir(device.root.join("replacement")).unwrap();
    replacement.auto_sync_on_exit = false;
    configure_cloud(data, replacement).unwrap();
    assert_eq!(profiles::list(data).unwrap().len(), 2);
    fs::rename(&last, device.root.join("away")).unwrap();
    let partial = probe_cloud_health(data);
    assert_eq!(partial.status, "degraded");
    assert_eq!(partial.repositories.len(), 3);
    assert_eq!(partial.repositories[0].id, None);
    assert_eq!(partial.repositories[1].id.as_ref(), Some(&next.id));
    assert_eq!(partial.repositories[1].status, "connected");
    assert_eq!(partial.repositories[2].status, "offline");
    assert!(partial.repositories[2].error.is_some());
    profiles::configure(data, Some(&next.id), input(&extra)).unwrap();
    let failed = probe_cloud_health(data);
    assert_eq!(failed.status, "auth_error");
    assert_eq!(failed.repositories[1].status, "auth_error");
    assert_eq!(failed.repositories[2].status, "offline");
    let mut corrected = input(&extra);
    corrected.passphrase = Some("second fixture".into());
    profiles::configure(data, Some(&next.id), corrected).unwrap();
    let (old, generation) = mark_pending_cloud(data, "g", "conflict", None)
        .unwrap()
        .unwrap();
    let promoted = clear_cloud_config(data).unwrap();
    assert_eq!(promoted.known_repo_id, next.status.known_repo_id);
    assert!(!promoted.auto_sync_on_exit);
    assert_eq!(
        export_cloud_passphrase(data, None).unwrap().as_deref(),
        Some("second fixture")
    );
    assert_eq!(profiles::list(data).unwrap()[0].id, rows[1].id);
    confirm_pending_cloud(data, "g", Some(&old), Some(generation));
    let pending = list_pending_cloud(data);
    assert_eq!(pending.len(), 1);
    assert_ne!(pending[0].destination_id, old);
    assert_eq!(pending[0].reason, "conflict");
}

// spec: HOST-SAVE-22
#[test]
fn paused_slots_keep_identity_and_only_active_destinations_participate() {
    let d = TestCloudDevice::new("pause", "Host", "v902");
    let data = &d.data_dir;
    let a = d.root.join("primary");
    let b = d.root.join("extra");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    configure_cloud(data, input(&a)).unwrap();
    profiles::configure(data, None, input(&b)).unwrap();
    d.write_save("slot.sav", b"before");
    run(&d).unwrap();
    let before = load_cloud_config(data);
    let slot = profiles::list(data).unwrap().remove(0);
    let extra = Some(slot.id.as_str());
    let old = audit_heads(&d);
    profiles::set_paused(data, None, true).unwrap();
    assert_eq!(probe_cloud_health(data).repositories[0].status, "paused");
    assert!(test_cloud_connection(data, None).is_err());
    assert_eq!(probe_cloud_health(data).status, "connected");
    d.write_save("slot.sav", b"after");
    assert_eq!(
        run(&d).unwrap().disposition(),
        save_sync::ReportDisposition::Confirmed
    );
    profiles::set_paused(data, extra, true).unwrap();
    assert_eq!(probe_cloud_health(data).status, "paused");
    let group = audit_open(&d);
    assert!(group.resolve::<()>(|_| unreachable!()).is_err());
    assert!(group.sync_with(data, |_| unreachable!()).is_err());
    profiles::set_paused(data, None, false).unwrap();
    assert_eq!(before, load_cloud_config(data));
    assert_eq!(audit_heads(&d).seq, old.seq);
    run(&d).unwrap();
    assert!(audit_heads(&d).seq > old.seq);
    profiles::set_paused(data, extra, false).unwrap();
    let resumed = profiles::list(data).unwrap().remove(0);
    assert_eq!(resumed.id, slot.id);
    assert_eq!(resumed.status.known_repo_id, slot.status.known_repo_id);
    assert_eq!(
        export_cloud_passphrase(data, extra).unwrap(),
        input(&b).passphrase
    );
    assert_eq!(probe_cloud_health(data).status, "connected");
    let mut legacy = serde_json::to_value(before).unwrap();
    legacy.as_object_mut().unwrap().remove("paused");
    assert!(
        !serde_json::from_value::<CloudConfig>(legacy)
            .unwrap()
            .paused
    );
}

// spec: HOST-SAVE-8 HOST-SAVE-22
#[test]
fn idle_prefetch_only_warms_verified_content_for_recent_active_games() {
    let author = TestCloudDevice::new("prefetch_a", "Host", "v902");
    let reader = TestCloudDevice::new("prefetch_b", "Phone", "v902");
    let path = author.root.join("shared");
    fs::create_dir(&path).unwrap();
    for d in [&author, &reader] {
        configure_cloud(&d.data_dir, input(&path)).unwrap();
    }
    author.write_save("slot.sav", b"published");
    run(&author).unwrap();
    let heads = audit_heads(&author);
    let head = heads.works["vndb:v902"].values().next().unwrap();
    let data = &reader.data_dir;
    reader.write_save("slot.sav", b"untouched");
    let before = save_sync::load_sync_state(data).unwrap();
    let mut recent = reader.game.clone();
    recent.last_played = Some(5);
    let mut other = recent.clone();
    other.id = "older".into();
    other.vndb.as_mut().unwrap().id = "v903".into();
    other.last_played = Some(4);
    let activity = crate::game_storage::Activity::default();
    let check =
        |games: &[LibraryGame], bytes| prefetch::pass(data, games, &activity, 1, bytes).unwrap();
    let cached = || save_sync::load_cached_remote_revision(data, &head.head_rev);
    let games = [other, recent];
    check(&games, 1);
    assert!(cached().is_none());
    check(&games[..1], 1 << 20);
    assert!(cached().is_none());
    let lease = activity.acquire().unwrap();
    check(&games, 1 << 20);
    drop(lease);
    assert!(cached().is_none());
    profiles::set_paused(data, None, true).unwrap();
    check(&games, 1 << 20);
    assert!(cached().is_none());
    profiles::set_paused(data, None, false).unwrap();
    let blob = audit_data_file(&path);
    let original = fs::read(&blob).unwrap();
    fs::write(&blob, b"corrupt").unwrap();
    check(&games, 1 << 20);
    assert!(cached().is_none());
    assert_eq!(fs::read(&blob).unwrap(), b"corrupt");
    fs::write(blob, original).unwrap();
    check(&games, 1 << 20);
    let rev = cached().unwrap();
    let sha = &rev.groups[0].files[0].sha256;
    assert!(crate::save_sets::CasStore::new(data).has_valid_blob(sha));
    assert_eq!(save_sync::load_sync_state(data).unwrap(), before);
    assert_eq!(reader.read_save("slot.sav"), b"untouched");
    assert_eq!(audit_heads(&author), heads);
    assert!(load_cloud_config(data).known_repo_id.is_none());
    let empty = reader.root.join("empty");
    fs::create_dir(&empty).unwrap();
    configure_cloud(data, input(&empty)).unwrap();
    check(&games, 1 << 20);
    assert_eq!(fs::read_dir(empty).unwrap().count(), 0);
}

// spec: HOST-SAVE-9 HOST-SAVE-10 HOST-SAVE-21 HOST-SAVE-22
#[test]
fn smb_bundle_and_secondary_handoff() {
    let a = TestCloudDevice::new("smb_bundle", "A", "v133");
    let b = TestCloudDevice::new("smb_receive", "B", "v133");
    let mut cfg = input(&a.root);
    cfg.backend = CloudBackendConfig::Smb {
        server: "example.org".into(),
        share: "saves".into(),
        folder: "folder".into(),
        username: String::new(),
    };
    cfg.webdav_password = Some("fixture-password".into());
    configure_cloud(&a.data_dir, cfg).unwrap();
    let uri = export_cloud_bundle(&a.data_dir, None, Some("123456")).unwrap();
    import_cloud_bundle(&b.data_dir, &uri, false, Some("123456")).unwrap();
    assert_eq!(
        export_cloud_bundle(&a.data_dir, None, None).unwrap(),
        export_cloud_bundle(&b.data_dir, None, None).unwrap()
    );
    assert_eq!(
        load_cloud_secrets_unlocked(&b.data_dir)
            .unwrap()
            .0
            .webdav_password
            .as_deref(),
        Some("fixture-password")
    );
    let mut second = input(&a.root);
    second.backend = CloudBackendConfig::WebDav {
        url: "https://example.org/path".into(),
        username: "test".into(),
        allow_insecure_http: false,
    };
    profiles::configure(&a.data_dir, None, second).unwrap();
    let (rows, bytes) = handoff::prepare(&a.data_dir, vec![], "sender", false).unwrap();
    let preview = serde_json::to_value(&rows).unwrap();
    assert_eq!(preview[0]["bucketOrShare"], "saves");
    assert!(!preview.to_string().contains("fixture-password"));
    assert!(!preview.to_string().contains("/path"));
    let outcome = handoff::accept(&b.data_dir, &bytes, &rows, false, "sender").unwrap();
    assert_eq!((outcome.imported_count, outcome.updated_count), (1, 1));
    assert_eq!(
        handoff::accept(&b.data_dir, &bytes, &rows, false, "sender")
            .unwrap()
            .updated_count,
        2
    );
    let id = profiles::members(&a.data_dir).unwrap().remove(0);
    let (rows, bytes) = handoff::prepare(&a.data_dir, vec![Some(id)], "sender", false).unwrap();
    handoff::accept(&b.data_dir, &bytes, &rows, true, "sender").unwrap();
    assert!(matches!(
        read_config(&b.data_dir).backend,
        CloudBackendConfig::WebDav { .. }
    ));
    assert!(profiles::members(&b.data_dir).unwrap().is_empty());
}

// spec: HOST-SAVE-10 HOST-SAVE-21 HOST-SAVE-22
#[test]
fn saved_passphrase_opens_an_independent_repository() {
    let d = TestCloudDevice::new("reuse", "Desktop", "v152");
    let data = &d.data_dir;
    let a = d.root.join("one");
    let b = d.root.join("two");
    for dir in [&a, &b] {
        fs::create_dir(dir).unwrap();
    }
    configure_cloud(data, input(&a)).unwrap();
    let mut next = input(&b);
    next.passphrase = None;
    next.reuse_passphrase_from = Some("../invalid".into());
    assert!(profiles::configure(data, None, next.clone()).is_err());
    next.reuse_passphrase_from = Some("primary".into());
    profiles::configure(data, None, next.clone()).unwrap();
    d.write_save("one.sav", b"progress");
    run(&d).unwrap();
    let id = profiles::members(data).unwrap().remove(0);
    let slot = profiles::selected(data, Some(&id)).unwrap();
    let meta = |root: &Path| {
        serde_json::from_slice::<RemoteRepoMeta>(&fs::read(root.join("repo.json")).unwrap())
            .unwrap()
    };
    let first = meta(&a);
    let second = meta(&b);
    assert_ne!(first.repo_id, second.repo_id);
    assert_ne!(
        serde_json::to_value(first.encryption.unwrap()).unwrap(),
        serde_json::to_value(second.encryption.unwrap()).unwrap()
    );
    assert!(
        test_repository_connection(data, &slot, Some(next.clone()))
            .unwrap()
            .repo_existed
    );
    next.reuse_passphrase_from = Some(id.clone());
    assert!(
        test_cloud_connection(data, Some(next))
            .unwrap()
            .repo_existed
    );
    let mut changed = input(&a);
    changed.passphrase = Some("changed".into());
    configure_cloud(data, changed).unwrap();
    assert_eq!(
        export_cloud_passphrase(data, Some(&id)).unwrap(),
        input(&b).passphrase
    );
}
