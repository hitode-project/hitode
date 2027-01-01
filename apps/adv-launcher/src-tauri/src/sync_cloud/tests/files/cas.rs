use super::*;

// spec: HOST-SAVE-8, HOST-SAVE-22
#[test]
fn audit_pollution_local_corrupt_cas_never_reaches_empty_store() {
    let d = TestCloudDevice::new("local_cas", "Player", "v4514");
    let other = TestCloudDevice::new("local_reader", "Reader", "v4514");
    let a = d.root.join("p");
    let b = d.root.join("q");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    configure_cloud(&d.data_dir, input(&a)).unwrap();
    configure_cloud(&other.data_dir, input(&b)).unwrap();
    d.write_save(AUDIT_SLOT, AUDIT_VALUE);
    run(&d).unwrap();
    let local = audit_data_file(&d.data_dir.join("save-store"));
    let backup = fs::read(&local).unwrap();
    fs::write(&local, &backup[..2]).unwrap();
    profiles::configure(&d.data_dir, None, input(&b)).unwrap();
    // Remove the only healthy source before trying to seed the empty destination.
    let off = d.root.join("offline");
    fs::rename(&a, &off).unwrap();
    let first = run(&d).unwrap();
    assert_ne!(first.disposition(), save_sync::ReportDisposition::Confirmed);
    assert!(!list_pending_cloud(&d.data_dir).is_empty());
    run(&other).unwrap();
    assert!(audit_live(&other).is_none());
    fs::rename(&off, &a).unwrap();
    assert_eq!(
        run(&d).unwrap().disposition(),
        save_sync::ReportDisposition::Confirmed
    );
    assert_eq!(fs::read(&local).unwrap(), backup);
    run(&other).unwrap();
    assert_eq!(audit_live(&other).as_deref(), Some(AUDIT_VALUE));
}
