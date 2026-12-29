//! Associate a resolved MF source with the byte stream it retains. Both URL
//! and byte-stream resolution, synchronous or asynchronous, use this handler.
//! Only the public IMFByteStreamHandler and IMFAsyncResult arguments are used.
use super::Body;
use adv_cpu::backend::GuestExt;
use adv_machine::{Conv, Env, Outcome};

const BEGIN: &str = "winegstreamer.dll!stream_handler_BeginCreateObject";
const END: &str = "winegstreamer.dll!stream_handler_EndCreateObject";
const SHUTDOWN: &str = "winegstreamer.dll!media_source_Shutdown";
const SOURCE_RELEASE: &str = "winegstreamer.dll!media_source_Release";
const RELEASE: &str = "mf.dll!activate_object_Release";

pub struct MediaSources {
    pub resolved: fn(&mut Env<'_>, u32, u32),
    pub released: fn(&mut Env<'_>, u32),
}

#[derive(Default)]
struct Pending(std::collections::HashMap<(u32, u32), u32>);

pub(super) fn required(name: &str) -> bool {
    matches!(name, BEGIN | END | SHUTDOWN | RELEASE | SOURCE_RELEASE)
}

pub(super) fn bodies() -> [Body; 5] {
    let body = |name: &'static str, argc, handler| Body {
        name: name.into(),
        conv: Conv::Stdcall { argc },
        body: None,
        handler,
        direct: None,
    };
    [
        body(BEGIN, 8, begin),
        body(END, 4, end),
        body(SHUTDOWN, 1, shutdown),
        body(RELEASE, 1, release),
        body(SOURCE_RELEASE, 1, release),
    ]
}

fn begin(env: &mut Env<'_>) -> Outcome {
    let Some(original) = super::trampoline_for(env) else {
        return super::resume_original(env);
    };
    let args: [u32; 8] = std::array::from_fn(|i| env.arg(i as u32));
    let key = (args[0], args[7]);
    if env.ext.try_get::<MediaSources>().is_none() {
        return super::resume_original(env);
    }
    env.ext.get_or_default::<Pending>().0.insert(key, args[1]);
    Outcome::call(original, args, move |env, result| {
        let hr = result.value();
        if (hr as i32) < 0 {
            env.ext.get_mut::<Pending>().0.remove(&key);
        }
        Outcome::Return(hr)
    })
}

fn end(env: &mut Env<'_>) -> Outcome {
    let Some(original) = super::trampoline_for(env) else {
        return super::resume_original(env);
    };
    let args: [u32; 4] = std::array::from_fn(|i| env.arg(i as u32));
    let Ok(get_state) = env
        .cpu
        .read_u32(args[1])
        .and_then(|vt| env.cpu.read_u32(vt + 7 * 4))
    else {
        return super::resume_original(env);
    };
    Outcome::call(get_state, [args[1]], move |_, state| {
        let key = (args[0], state.value());
        Outcome::call(original, args, move |env, result| {
            let hr = result.value();
            if let Some(stream) = env.ext.get_or_default::<Pending>().0.remove(&key)
                && hr == 0
                && let Ok(source) = env.cpu.read_u32(args[3])
            {
                (env.ext.get::<MediaSources>().resolved)(env, source, stream);
            }
            Outcome::Return(hr)
        })
    })
}

fn shutdown(env: &mut Env<'_>) -> Outcome {
    if let Some(sources) = env.ext.try_get::<MediaSources>() {
        (sources.released)(env, env.arg(0));
    }
    super::resume_original(env)
}

fn release(env: &mut Env<'_>) -> Outcome {
    let Some(original) = super::trampoline_for(env) else {
        return super::resume_original(env);
    };
    let object = env.arg(0);
    Outcome::call(original, [object], move |env, result| {
        let refs = result.value();
        if refs == 0
            && let Some(sources) = env.ext.try_get::<MediaSources>()
        {
            (sources.released)(env, object);
        }
        Outcome::Return(refs)
    })
}
