//! Replacement `version.dll` image on the Wine userland. Wine 11's exports
//! forward directly to the retained original module (`wineversion.dll`), while
//! `GetFileVersionInfoByHandle` (ordinal 2 on Windows) resolves the file handle
//! through ordinary IAT calls so version.dll proxy DLLs and direct callers work.
use std::fs;
use std::path::Path;

use adv_abi::dll::{Export, Forwarder, Import, ModuleImage};
use adv_abi::{Conv, Registry};
use adv_cpu::backend::{Backend, GuestExt};
use adv_machine::{Env, Machine, Outcome};
use adv_pe::{ImportModule, ImportName};

const MODULE: &str = "version.dll";
const ORIGINAL: &str = "wineversion.dll";
const KERNEL32: &str = "kernel32.dll";

const LMEM_FIXED: u32 = 0;
const VOLUME_NAME_DOS: u32 = 0;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_NOACCESS: u32 = 998;

const EXPORTS: [Export<'static>; 1] = [Export {
    name: "GetFileVersionInfoByHandle",
    ordinal: 2,
}];

const FORWARDERS: [Forwarder<'static>; 16] = [
    Forwarder {
        name: "GetFileVersionInfoA",
        ordinal: 1,
        target: "wineversion.GetFileVersionInfoA",
    },
    Forwarder {
        name: "GetFileVersionInfoExA",
        ordinal: 3,
        target: "wineversion.GetFileVersionInfoExA",
    },
    Forwarder {
        name: "GetFileVersionInfoExW",
        ordinal: 4,
        target: "wineversion.GetFileVersionInfoExW",
    },
    Forwarder {
        name: "GetFileVersionInfoSizeA",
        ordinal: 5,
        target: "wineversion.GetFileVersionInfoSizeA",
    },
    Forwarder {
        name: "GetFileVersionInfoSizeExA",
        ordinal: 6,
        target: "wineversion.GetFileVersionInfoSizeExA",
    },
    Forwarder {
        name: "GetFileVersionInfoSizeExW",
        ordinal: 7,
        target: "wineversion.GetFileVersionInfoSizeExW",
    },
    Forwarder {
        name: "GetFileVersionInfoSizeW",
        ordinal: 8,
        target: "wineversion.GetFileVersionInfoSizeW",
    },
    Forwarder {
        name: "GetFileVersionInfoW",
        ordinal: 9,
        target: "wineversion.GetFileVersionInfoW",
    },
    Forwarder {
        name: "VerFindFileA",
        ordinal: 10,
        target: "wineversion.VerFindFileA",
    },
    Forwarder {
        name: "VerFindFileW",
        ordinal: 11,
        target: "wineversion.VerFindFileW",
    },
    Forwarder {
        name: "VerInstallFileA",
        ordinal: 12,
        target: "wineversion.VerInstallFileA",
    },
    Forwarder {
        name: "VerInstallFileW",
        ordinal: 13,
        target: "wineversion.VerInstallFileW",
    },
    Forwarder {
        name: "VerLanguageNameA",
        ordinal: 14,
        target: "wineversion.VerLanguageNameA",
    },
    Forwarder {
        name: "VerLanguageNameW",
        ordinal: 15,
        target: "wineversion.VerLanguageNameW",
    },
    Forwarder {
        name: "VerQueryValueA",
        ordinal: 16,
        target: "wineversion.VerQueryValueA",
    },
    Forwarder {
        name: "VerQueryValueW",
        ordinal: 17,
        target: "wineversion.VerQueryValueW",
    },
];

#[derive(Clone, Copy)]
struct Imports {
    get_final_path: Import,
    local_alloc: Import,
    local_free: Import,
    get_last_error: Import,
    set_last_error: Import,
    info_size_w: Import,
    info_w: Import,
    info_size_ex_w: Import,
    info_ex_w: Import,
}

impl Imports {
    fn bind(env: &Env<'_>) -> Result<Self, String> {
        let get = |dll, name| {
            Import::bind(env, dll, name)
                .ok_or_else(|| format!("{MODULE}: missing import {dll}!{name}"))
        };
        Ok(Self {
            get_final_path: get(KERNEL32, "GetFinalPathNameByHandleW")?,
            local_alloc: get(KERNEL32, "LocalAlloc")?,
            local_free: get(KERNEL32, "LocalFree")?,
            get_last_error: get(KERNEL32, "GetLastError")?,
            set_last_error: get(KERNEL32, "SetLastError")?,
            info_size_w: get(ORIGINAL, "GetFileVersionInfoSizeW")?,
            info_w: get(ORIGINAL, "GetFileVersionInfoW")?,
            info_size_ex_w: get(ORIGINAL, "GetFileVersionInfoSizeExW")?,
            info_ex_w: get(ORIGINAL, "GetFileVersionInfoExW")?,
        })
    }
}

pub(super) fn register(registry: &mut Registry) {
    registry.add(
        MODULE,
        "GetFileVersionInfoByHandle",
        Conv::Stdcall { argc: 4 },
        get_file_version_info_by_handle,
    );
}

pub(super) fn install<B: Backend>(machine: &mut Machine<B>, drive: &Path) -> Result<(), String> {
    let system = adv_unix::builtin::system_directory(drive);
    let path = system.join(MODULE);
    let retained = system.join(ORIGINAL);
    let wine = if path.is_symlink() {
        let wine = fs::read(&path).map_err(|e| e.to_string())?;
        if !fs::read(&retained).is_ok_and(|existing| existing == wine) {
            fs::write(&retained, &wine).map_err(|e| e.to_string())?;
        }
        wine
    } else {
        fs::read(&retained).map_err(|e| e.to_string())?
    };
    let imports = [
        ImportModule {
            dll: KERNEL32.into(),
            imports: [
                "GetFinalPathNameByHandleW",
                "LocalAlloc",
                "LocalFree",
                "GetLastError",
                "SetLastError",
            ]
            .into_iter()
            .map(pe_import)
            .collect(),
        },
        ImportModule {
            dll: ORIGINAL.into(),
            imports: [
                "GetFileVersionInfoSizeW",
                "GetFileVersionInfoW",
                "GetFileVersionInfoSizeExW",
                "GetFileVersionInfoExW",
            ]
            .into_iter()
            .map(pe_import)
            .collect(),
        },
    ];
    let image = ModuleImage::build_replacing_with_forwarders(
        machine,
        MODULE,
        &EXPORTS,
        &FORWARDERS,
        &imports,
        &wine,
    )?;
    adv_unix::builtin::install(drive, &image).map_err(|e| e.to_string())?;
    Ok(())
}

fn pe_import(name: &str) -> adv_pe::Import {
    adv_pe::Import {
        name: ImportName::Name {
            hint: 0,
            name: name.into(),
        },
        iat_rva: 0,
    }
}

fn fail_with_error(env: &mut Env<'_>, imports: Imports, error: u32) -> Outcome {
    imports
        .set_last_error
        .call(env, [error], |_, _| Outcome::Return(0))
}

fn free_and_fail(env: &mut Env<'_>, imports: Imports, temp: u32, out: u32) -> Outcome {
    imports.get_last_error.call(env, [], move |env, error| {
        let code = error.value();
        let finish = move |env: &mut Env<'_>| fail_with_error(env, imports, code);
        let free_temp = move |env: &mut Env<'_>| {
            if temp != 0 {
                imports
                    .local_free
                    .call(env, [temp], move |env, _| finish(env))
            } else {
                finish(env)
            }
        };
        if out != 0 {
            imports
                .local_free
                .call(env, [out], move |env, _| free_temp(env))
        } else {
            free_temp(env)
        }
    })
}

fn get_file_version_info_by_handle(env: &mut Env<'_>) -> Outcome {
    let dw_flags = env.arg(0);
    let h_file = env.arg(1);
    let lplp_data = env.arg(2);
    let pdw_len = env.arg(3);
    let imports = match Imports::bind(env) {
        Ok(imports) => imports,
        Err(error) => return Outcome::Fail(error),
    };
    if lplp_data == 0 || pdw_len == 0 {
        return fail_with_error(env, imports, ERROR_INVALID_PARAMETER);
    }
    imports
        .get_final_path
        .call(env, [h_file, 0, 0, VOLUME_NAME_DOS], move |env, needed| {
            let needed_chars = needed.value();
            if needed_chars == 0 {
                return Outcome::Return(0);
            }
            let Some(path_bytes) = needed_chars.checked_mul(2) else {
                return fail_with_error(env, imports, ERROR_INVALID_PARAMETER);
            };
            let Some(aligned) = path_bytes.checked_next_multiple_of(4) else {
                return fail_with_error(env, imports, ERROR_INVALID_PARAMETER);
            };
            let Some(total_bytes) = aligned.checked_add(4) else {
                return fail_with_error(env, imports, ERROR_INVALID_PARAMETER);
            };
            imports
                .local_alloc
                .call(env, [LMEM_FIXED, total_bytes], move |env, temp| {
                    let temp_buf = temp.value();
                    if temp_buf == 0 {
                        return Outcome::Return(0);
                    }
                    let dummy_ptr = temp_buf.wrapping_add(aligned);
                    imports.get_final_path.call(
                        env,
                        [h_file, temp_buf, needed_chars, VOLUME_NAME_DOS],
                        move |env, written| {
                            let written_chars = written.value();
                            if written_chars == 0 || written_chars >= needed_chars {
                                return free_and_fail(env, imports, temp_buf, 0);
                            }
                            let on_size = move |env: &mut Env<'_>, size: u32| {
                                if size == 0 {
                                    return free_and_fail(env, imports, temp_buf, 0);
                                }
                                imports.local_alloc.call(
                                    env,
                                    [LMEM_FIXED, size],
                                    move |env, out| {
                                        let out_buf = out.value();
                                        if out_buf == 0 {
                                            return free_and_fail(env, imports, temp_buf, 0);
                                        }
                                        let on_read = move |env: &mut Env<'_>, ok: u32| {
                                            if ok == 0 {
                                                return free_and_fail(
                                                    env, imports, temp_buf, out_buf,
                                                );
                                            }
                                            imports.local_free.call(
                                                env,
                                                [temp_buf],
                                                move |env, _| {
                                                    if env
                                                        .cpu
                                                        .write_u32(lplp_data, out_buf)
                                                        .is_err()
                                                        || env.cpu.write_u32(pdw_len, size).is_err()
                                                    {
                                                        return imports.local_free.call(
                                                            env,
                                                            [out_buf],
                                                            move |env, _| {
                                                                fail_with_error(
                                                                    env,
                                                                    imports,
                                                                    ERROR_NOACCESS,
                                                                )
                                                            },
                                                        );
                                                    }
                                                    Outcome::Return(1)
                                                },
                                            )
                                        };
                                        if dw_flags == 0 {
                                            imports.info_w.call(
                                                env,
                                                [temp_buf, 0, size, out_buf],
                                                move |env, res| on_read(env, res.value()),
                                            )
                                        } else {
                                            imports.info_ex_w.call(
                                                env,
                                                [dw_flags, temp_buf, 0, size, out_buf],
                                                move |env, res| on_read(env, res.value()),
                                            )
                                        }
                                    },
                                )
                            };
                            if dw_flags == 0 {
                                imports.info_size_w.call(
                                    env,
                                    [temp_buf, dummy_ptr],
                                    move |env, res| on_size(env, res.value()),
                                )
                            } else {
                                imports.info_size_ex_w.call(
                                    env,
                                    [dw_flags, temp_buf, dummy_ptr],
                                    move |env, res| on_size(env, res.value()),
                                )
                            }
                        },
                    )
                })
        })
}
