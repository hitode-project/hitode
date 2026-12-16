//! Path-free report tags for GPU and display errors (REPORT-FAIL-3).
//!
//! Only fixed phrases written in this workspace become tags. A parameter
//! after them survives only when it is a number, an identifier or a Vulkan
//! result; any other text, such as a driver or loader message, is dropped.

/// The presenter's `display <phase>: <error>` prefixes.
const DISPLAY_PHASES: [&str; 7] = [
    "open", "start", "present", "service", "rebuild", "settings", "surface",
];

/// The texts `adv_gpu::Error`, `adv_device::gpu::Error` and
/// `adv_display::Error` display, and the GPU owner's fixed failures, each
/// with its kind.
const KINDS: [(&str, &str); 15] = [
    ("GPU unavailable: ", "unavailable"),
    ("GPU device lost: ", "device_lost"),
    ("invalid GPU request: ", "invalid"),
    ("unsupported GPU request: ", "unsupported"),
    ("GPU compile failed: ", "compile"),
    ("compositor device lost: ", "compositor_lost"),
    ("GPU out of memory: ", "out_of_memory"),
    ("GPU out of memory", "out_of_memory"),
    ("GPU resource busy", "busy"),
    ("GPU command resource budget exhausted", "busy"),
    ("compositor surface lost", "surface_lost"),
    ("GPU owner stopped", "owner_stopped"),
    ("adv-gfx-worker stopped", "worker_stopped"),
    ("GPU readback cancelled", "readback_cancelled"),
    ("D3D11 present: ", "d3d11_present"),
];

const MAX_CODE: usize = 64;
const MAX_PARAMETER: usize = 32;

/// `(source, op, code)` for a GPU or display error: `display` and
/// `<phase>:<kind>` for one the presenter reported, `gpu` and the kind for
/// one from elsewhere, and the detail tag as the code.
pub(crate) fn classify(message: &str) -> Option<(&'static str, String, Option<String>)> {
    let phase = message.strip_prefix("display ").and_then(|rest| {
        DISPLAY_PHASES.iter().find_map(|&phase| {
            let body = rest.strip_prefix(phase)?.strip_prefix(": ")?;
            Some((phase, body))
        })
    });
    let (source, phase, body) = match phase {
        Some((phase, body)) => ("display", Some(phase), body),
        None => ("gpu", None, message),
    };
    let kind = KINDS
        .iter()
        .find_map(|&(text, kind)| body.strip_prefix(text).map(|rest| (kind, rest)));
    let (kind, rest) = match (kind, phase) {
        (Some(kind), _) => kind,
        (None, Some(_)) => ("other", ""),
        (None, None) => return None,
    };
    let op = match phase {
        Some(phase) => format!("{phase}:{kind}"),
        None => kind.to_owned(),
    };
    Some((source, op, detail(rest)))
}

/// The detail's fixed leading phrase as words joined by `_`, then `:` and
/// its parameter when that is safe. Vulkan results become `vk:<op>:<result>`.
fn detail(text: &str) -> Option<String> {
    if let Some(rest) = text.strip_prefix("Vulkan") {
        let call = rest
            .strip_prefix(" (")
            .and_then(|inner| inner.rsplit_once("): "))
            .map(|(op, result)| (phrase(op), result))
            .or_else(|| rest.strip_prefix(": ").map(|result| (None, result)));
        if let Some((op, result)) = call {
            let result = vulkan_result(result)?;
            return Some(fit(&format!("vk:{}", op.unwrap_or_default()), &result));
        }
    }
    let (head, tail) = match text.split_once(": ") {
        Some((head, tail)) => (head, Some(tail)),
        None => (text, None),
    };
    let head = phrase(head)?;
    match tail.and_then(parameter) {
        Some(parameter) => Some(fit(&head, &parameter)),
        None => Some(fit(&head, "")),
    }
}

/// The words before any quoted, bracketed or formatted value; none when the
/// phrase could name a path.
fn phrase(text: &str) -> Option<String> {
    let text = text.split(['"', '\'', '{', '[', '(', '<']).next()?;
    if text.contains(['/', '\\']) {
        return None;
    }
    let words: Vec<&str> = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    (!words.is_empty()).then(|| words.join("_"))
}

/// A number, an identifier such as a format name, or an errno.
fn parameter(text: &str) -> Option<String> {
    let text = text.trim();
    let digits = text.strip_prefix('-').unwrap_or(text);
    let number =
        !digits.is_empty() && digits.len() <= 12 && digits.bytes().all(|b| b.is_ascii_digit());
    let identifier = text.len() <= MAX_PARAMETER
        && text.starts_with(|c: char| c.is_ascii_alphabetic())
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if number || identifier {
        return Some(text.to_owned());
    }
    super::extract_errno(text)
}

/// A `vk::Result` as ash prints it: its name, or its number when unnamed.
fn vulkan_result(text: &str) -> Option<String> {
    let text = text.trim();
    let named = text.len() <= 40
        && text.starts_with(|c: char| c.is_ascii_uppercase())
        && text
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    let digits = text.strip_prefix('-').unwrap_or(text);
    let number =
        !digits.is_empty() && digits.len() <= 12 && digits.bytes().all(|b| b.is_ascii_digit());
    (named || number).then(|| text.to_owned())
}

/// `head:parameter` within the report's code limit, shortening the head.
fn fit(head: &str, parameter: &str) -> String {
    let room = if parameter.is_empty() {
        MAX_CODE
    } else {
        MAX_CODE - parameter.len() - 1
    };
    let head = head[..head.len().min(room)].trim_end_matches(['_', ':']);
    if parameter.is_empty() {
        head.to_owned()
    } else if head.is_empty() {
        parameter.to_owned()
    } else {
        format!("{head}:{parameter}")
    }
}

#[cfg(test)]
mod tests {
    use super::classify;

    /// A message and the source, op and code it must yield.
    type Case = (
        &'static str,
        (&'static str, &'static str, Option<&'static str>),
    );

    fn tags(message: &str) -> Option<(&'static str, String, Option<String>)> {
        classify(message)
    }

    // spec: REPORT-FAIL-3
    #[test]
    fn display_errors_carry_phase_kind_and_detail() {
        let cases: [Case; 19] = [
            (
                "display present: GPU unavailable: AHardwareBuffer allocation: -22",
                (
                    "display",
                    "present:unavailable",
                    Some("AHardwareBuffer_allocation:-22"),
                ),
            ),
            (
                "display service: GPU device lost: Vulkan device lost",
                ("display", "service:device_lost", Some("Vulkan_device_lost")),
            ),
            (
                "display present: GPU unavailable: Vulkan (graphics pipeline: display output): ERROR_UNKNOWN",
                (
                    "display",
                    "present:unavailable",
                    Some("vk:graphics_pipeline_display_output:ERROR_UNKNOWN"),
                ),
            ),
            (
                "display present: GPU unavailable: Vulkan: ERROR_OUT_OF_POOL_MEMORY",
                (
                    "display",
                    "present:unavailable",
                    Some("vk:ERROR_OUT_OF_POOL_MEMORY"),
                ),
            ),
            (
                "display present: GPU unavailable: image view format Bgra8Srgb",
                (
                    "display",
                    "present:unavailable",
                    Some("image_view_format_Bgra8Srgb"),
                ),
            ),
            (
                "display rebuild: unsupported GPU request: compact pipeline exceeds the device descriptor limits",
                (
                    "display",
                    "rebuild:unsupported",
                    Some("compact_pipeline_exceeds_the_device_descriptor_limits"),
                ),
            ),
            (
                "display present: GPU out of memory",
                ("display", "present:out_of_memory", None),
            ),
            (
                "GPU out of memory: Vulkan (graphics pipeline): ERROR_OUT_OF_HOST_MEMORY",
                (
                    "gpu",
                    "out_of_memory",
                    Some("vk:graphics_pipeline:ERROR_OUT_OF_HOST_MEMORY"),
                ),
            ),
            (
                "display present: GPU out of memory: Vulkan (AHB import memory): ERROR_OUT_OF_DEVICE_MEMORY",
                (
                    "display",
                    "present:out_of_memory",
                    Some("vk:AHB_import_memory:ERROR_OUT_OF_DEVICE_MEMORY"),
                ),
            ),
            (
                "GPU out of memory: AHardwareBuffer allocation: -12",
                (
                    "gpu",
                    "out_of_memory",
                    Some("AHardwareBuffer_allocation:-12"),
                ),
            ),
            (
                "GPU out of memory: image allocation: 4194304",
                ("gpu", "out_of_memory", Some("image_allocation:4194304")),
            ),
            (
                "display surface: compositor surface lost",
                ("display", "surface:surface_lost", None),
            ),
            (
                "display settings: something new",
                ("display", "settings:other", None),
            ),
            (
                "GPU unavailable: AHardwareBuffer allocation: -22",
                ("gpu", "unavailable", Some("AHardwareBuffer_allocation:-22")),
            ),
            (
                "display open: GPU unavailable: graphics canary failed",
                (
                    "display",
                    "open:unavailable",
                    Some("graphics_canary_failed"),
                ),
            ),
            (
                "display start: GPU owner stopped",
                ("display", "start:owner_stopped", None),
            ),
            (
                "GPU owner stopped before readback completed",
                ("gpu", "owner_stopped", Some("before_readback_completed")),
            ),
            (
                "D3D11 present: 0x887a0005",
                ("gpu", "d3d11_present", Some("0x887a0005")),
            ),
            (
                "GPU command resource budget exhausted",
                ("gpu", "busy", None),
            ),
        ];
        for (message, (source, op, code)) in cases {
            assert_eq!(
                tags(message),
                Some((source, op.to_owned(), code.map(str::to_owned))),
                "{message}"
            );
        }
    }

    // spec: REPORT-FAIL-1
    #[test]
    fn free_text_in_gpu_errors_never_becomes_a_tag() {
        let cases: [(&str, Option<&str>); 6] = [
            // Loader text names a library path.
            (
                "GPU unavailable: Vulkan loader: /system/lib64/libvulkan.so: not found",
                Some("Vulkan_loader"),
            ),
            // Driver and allocator messages are free text.
            (
                "GPU unavailable: memory allocation: Out of memory on heap 2",
                Some("memory_allocation"),
            ),
            (
                "GPU compile failed: shader validation: Error { kind: Type, span: 3..9 }",
                Some("shader_validation"),
            ),
            // Quoted names and formatted structures end the phrase.
            (
                "GPU compile failed: Vertex entry \"vs_main\" not found",
                Some("Vertex_entry"),
            ),
            (
                "invalid GPU request: present pool PoolDesc { width: 640, height: 480 }",
                Some("present_pool_PoolDesc"),
            ),
            // A phrase that could be a path is dropped whole.
            (r"GPU unavailable: saves\slot1.dat", None),
        ];
        for (message, code) in cases {
            let (_, _, tag) = tags(message).unwrap();
            assert_eq!(tag.as_deref(), code, "{message}");
            if let Some(tag) = tag {
                assert!(adv_report::is_safe_token(&tag, 64), "{tag}");
            }
        }
        assert_eq!(tags("open save/data.bin: denied"), None);
        let long = format!(
            "display present: GPU unavailable: {}: -22",
            "word ".repeat(40)
        );
        let (_, _, code) = tags(&long).unwrap();
        let code = code.unwrap();
        assert!(code.len() <= 64 && code.ends_with(":-22"), "{code}");
    }
}
