//! Common COM and attachment boundaries, independent of guest fixture pixels.
use super::*;
#[test]
fn binding_public_zero_getter_parent_retain_failures_and_final_release_are_one_common_owner() {
    let mut machine = super::super::tests::machine();
    let gpu = Gpu::request(!cfg!(any(target_os = "macos", target_os = "android")))
        .expect("test depth adapter");
    let image = gpu.depth(16, 12, DepthFormat::Depth24Stencil8).unwrap();
    let equal = gpu.target(16, 12, false).unwrap();
    let smaller = gpu.target(8, 6, false).unwrap();
    let mut env = Env {
        context: machine.sys.current,
        cpu: &mut machine.cpu,
        sys: &mut machine.sys,
        ext: &mut machine.ext,
        thunk: 0,
    };
    let (device, device_id, surface, id) = super::super::tests::setup(&mut env);
    if let Some(Payload::Resource(resource)) = env
        .ext
        .get::<State>()
        .com
        .get_identity_mut(&mut env.sys.objects, id)
    {
        resource.depth = Some(image.clone());
        resource.desc.Format = 75;
        resource.desc.Pool = 0;
        resource.desc.Usage = 2;
        resource.desc.Width = 16;
        resource.desc.Height = 12;
    }
    assert_eq!(
        set(&mut env, GuestPtr::new(device), GuestPtr::new(surface)),
        0
    );
    env.with_service_env(|e| targets::release_binding(e, Some(id))); // transfer the fixture's owner to binding
    assert_eq!(
        env.ext.get::<State>().com.references(&env.sys.objects, id),
        Some(0)
    );
    assert_eq!(
        env.ext
            .get::<State>()
            .com
            .references(&env.sys.objects, device_id),
        Some(1)
    );
    assert!(env.with_service_env(|e| attach(e, device, equal).unwrap().depth().is_some()));
    assert!(env.with_service_env(|e| attach(e, device, smaller).unwrap().depth().is_some()));
    assert!(env.with_service_env(|e| has_stencil(e, device)));
    let output = GuestPtr::<u32>::new(env.sys.vm.alloc(env.cpu, 4096, Prot::RW).unwrap());
    assert_eq!(get(&mut env, GuestPtr::new(device), output), 0);
    assert_eq!(output.read(env.cpu).unwrap(), surface);
    assert_eq!(
        env.ext.get::<State>().com.references(&env.sys.objects, id),
        Some(1)
    );
    assert_eq!(
        env.ext
            .get::<State>()
            .com
            .references(&env.sys.objects, device_id),
        Some(2)
    );
    assert_eq!(env.with_service_env(|e| release(e, surface)), 0);
    assert_eq!(
        env.ext
            .get::<State>()
            .com
            .references(&env.sys.objects, device_id),
        Some(1)
    );
    assert_eq!(
        env.ext
            .get::<State>()
            .com
            .add_ref_identity(&mut env.sys.objects, device_id),
        Some(2)
    );
    assert_eq!(get(&mut env, GuestPtr::new(device), output), OUT_OF_MEMORY);
    assert_eq!(output.read(env.cpu).unwrap(), 0);
    assert_eq!(
        env.ext.get::<State>().com.references(&env.sys.objects, id),
        Some(0)
    );
    assert_eq!(
        env.ext
            .get::<State>()
            .com
            .references(&env.sys.objects, device_id),
        Some(2)
    );
    env.ext
        .get::<State>()
        .com
        .release_identity(&mut env.sys.objects, device_id)
        .unwrap();
    env.cpu.protect(output.addr(), 4096, Prot::READ).unwrap();
    assert_eq!(get(&mut env, GuestPtr::new(device), output), INVALID);
    assert_eq!(
        env.ext.get::<State>().com.references(&env.sys.objects, id),
        Some(0)
    );
    assert_eq!(
        get(&mut env, GuestPtr::new(device), GuestPtr::new(u32::MAX - 1)),
        INVALID
    );
    env.cpu.protect(output.addr(), 4096, Prot::RW).unwrap();
    if let Some(Payload::Resource(resource)) = env
        .ext
        .get::<State>()
        .com
        .get_identity_mut(&mut env.sys.objects, id)
    {
        resource.desc.Format = 77;
    }
    assert!(
        !env.with_service_env(|e| has_stencil(e, device)),
        "D24X8 does not expose the physical backend's stencil component"
    );
    let (_foreign, foreign_id, foreign_surface, foreign) = super::super::tests::setup(&mut env);
    if let Some(Payload::Resource(resource)) = env
        .ext
        .get::<State>()
        .com
        .get_identity_mut(&mut env.sys.objects, foreign)
    {
        resource.depth = Some(image);
        resource.desc.Pool = 0;
    }
    assert_ne!(foreign_id, device_id);
    assert_eq!(
        set(
            &mut env,
            GuestPtr::new(device),
            GuestPtr::new(foreign_surface)
        ),
        INVALID
    );
    assert_eq!(
        env.with_service_env(|e| super::device(e, device).unwrap().depth_stencil),
        Some(id)
    );
    assert_eq!(set(&mut env, GuestPtr::new(device), GuestPtr::new(0)), 0);
    assert!(
        env.ext
            .get::<State>()
            .com
            .get_identity(&env.sys.objects, id)
            .is_none()
    );
    assert_eq!(get(&mut env, GuestPtr::new(device), output), 0x88760866);
    assert_eq!(output.read(env.cpu).unwrap(), 0);
}
