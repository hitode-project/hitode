//! Local JSON lines for extracted streams and explicitly requested probe diagnostics.

use adv_machine::probes::{Binding, End, Unbound};
use adv_runtime::wine::session::TextDelivery;
use adv_runtime::wine::text_records::{ProbeSpan, TextBatch, TextRecord};
use std::io::Write as _;
use std::path::Path;

pub(crate) struct TextLog {
    out: std::io::LineWriter<std::fs::File>,
}

impl TextLog {
    pub(crate) fn deliveries(log: &mut Option<Self>, entries: Vec<TextDelivery>) {
        let Some(this) = log else { return };
        let json = super::json;
        for entry in entries {
            let speaker = entry.speaker.as_deref().map_or_else(|| "null".into(), json);
            let ruby = entry
                .ruby
                .iter()
                .map(|ruby| {
                    format!(
                        "{{\"start\":{},\"end\":{},\"text\":{}}}",
                        ruby.start,
                        ruby.end,
                        json(&ruby.text)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            let choices = entry
                .choices
                .iter()
                .map(|choice| json(choice))
                .collect::<Vec<_>>()
                .join(",");
            let rect = entry
                .rect
                .map_or_else(|| "null".into(), |rect| format!("{rect:?}"));
            let source = entry
                .debug
                .source_chain
                .iter()
                .map(|name| json(name))
                .collect::<Vec<_>>()
                .join(",");
            let role = format!("{:?}", entry.role).to_ascii_lowercase();
            if let Err(error) = writeln!(
                this.out,
                "{{\"stream\":{},\"role\":{},\"speaker\":{speaker},\"text\":{},\"ruby\":[{ruby}],\"choices\":[{choices}],\"rect\":{rect},\"debug\":{{\"source_chain\":[{source}],\"learning_stops\":{},\"learning_faults\":{},\"steady_hits\":{}}}}}",
                entry.stream,
                json(&role),
                json(&entry.text),
                entry.debug.learning_stops,
                entry.debug.learning_faults,
                entry.debug.steady_hits
            ) {
                eprintln!("text log: {error}; logging stopped");
                *log = None;
                return;
            }
        }
    }

    pub(crate) fn open(path: Option<&Path>) -> Result<Option<Self>, String> {
        let Some(path) = path else { return Ok(None) };
        let file = std::fs::File::create(path)
            .map_err(|error| format!("text log {}: {error}", path.display()))?;
        Ok(Some(Self {
            out: std::io::LineWriter::new(file),
        }))
    }

    pub(crate) fn probes(log: &mut Option<Self>, batch: TextBatch) {
        let Some(this) = log else { return };
        let dropped = (batch.dropped != 0)
            .then(|| format!("{{\"kind\":\"dropped\",\"count\":{}}}", batch.dropped));
        let lines = dropped
            .into_iter()
            .chain(batch.records.iter().filter_map(probe));
        for line in lines {
            if let Err(error) = writeln!(this.out, "{line}") {
                eprintln!("text log: {error}; logging stopped");
                *log = None;
                return;
            }
        }
    }
}

fn binding(binding: &Binding) -> String {
    let at = match &binding.at {
        Ok(pc) => return format!("{{\"id\": {}, \"at\": {pc}}}", binding.id),
        Err(Unbound::NoImage) => "no image".into(),
        Err(Unbound::OutsideImage) => "outside the image".into(),
        Err(Unbound::NotExecutable) => "not executable".into(),
        Err(Unbound::Differs) => "other bytes".into(),
        Err(Unbound::Replaced) => "replaced".into(),
        Err(Unbound::Duplicate) => "duplicate id".into(),
        Err(Unbound::Refused(reason)) => reason.clone(),
    };
    format!(
        "{{\"id\": {}, \"unbound\": {}}}",
        binding.id,
        super::json(&at)
    )
}

fn span(span: Option<&ProbeSpan>) -> String {
    span.map_or("null".into(), |span| {
        let bytes: String = span
            .bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let end = match span.end {
            End::Complete => "complete",
            End::Terminated => "terminated",
            End::Truncated => "truncated",
            End::Unreadable => "unreadable",
            End::NotReady => "not ready",
        };
        format!(
            "{{\"address\": {}, \"bytes\": \"{bytes}\", \"end\": \"{end}\"}}",
            span.address
        )
    })
}

fn probe(record: &TextRecord) -> Option<String> {
    Some(match record {
        TextRecord::Probes(installed) => format!(
            "{{\"sequence\": {}, \"kind\": \"probes\", \"generation\": {}, \"bindings\": [{}]}}",
            installed.sequence,
            installed.generation,
            installed
                .bindings
                .iter()
                .map(binding)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        TextRecord::Probe(hit) => format!(
            "{{\"sequence\": {}, \"kind\": \"probe\", \"thread\": {}, \"probe\": {}, \
             \"generation\": {}, \"pc\": {}, \"regs\": {:?}, \"spans\": [{}], \"text\": {}}}",
            hit.sequence,
            hit.thread,
            hit.probe,
            hit.generation,
            hit.pc,
            hit.regs,
            hit.spans
                .iter()
                .map(|s| span(s.as_ref()))
                .collect::<Vec<_>>()
                .join(", "),
            hit.text
                .as_deref()
                .map_or_else(|| "null".into(), super::json),
        ),
        TextRecord::Stale(stale) => format!(
            "{{\"sequence\": {}, \"kind\": \"stale\", \"thread\": {}, \"probe\": {}, \"generation\": {}}}",
            stale.sequence, stale.thread, stale.probe, stale.generation
        ),
        _ => return None,
    })
}
