//! Bind local candidates to the current image before the next execution slice.
use super::{
    text_candidates::{Candidate, Directory},
    text_learning::{self, Edge},
};
use adv_cpu::{
    backend::{Guest, Prot},
    memory::WriterCode,
    probe::Dependency,
};
use adv_machine::{
    Machine,
    probes::{Request, Timing},
    text_records::StartupProbe,
};
use std::path::PathBuf;

pub(super) struct Early {
    pub instance: u64,
    pub code: WriterCode,
    pub edge: Edge,
    pub probe: StartupProbe,
    pub request: Request,
    path: PathBuf,
    saved: Candidate,
}

impl Early {
    pub fn bind(
        machine: &Machine<adv_cpu::Cpu>,
        image: (u32, u32, u64),
        writer_rva: u32,
        candidate: Candidate,
        path: PathBuf,
    ) -> Option<(u32, Self)> {
        let (base, size, instance) = image;
        let (rva, len) = candidate.span(writer_rva, size)?;
        let address = base.checked_add(rva)?;
        let writer = base.checked_add(writer_rva)?;
        if !machine.cpu.accessible(address, len, Prot::EXEC) {
            return None;
        }
        let mut bytes = vec![0; len as usize];
        machine.cpu.read(address, &mut bytes).ok()?;
        let code = WriterCode {
            base: address,
            writer,
            bytes,
        };
        let read = candidate.proposed_reader(&code)?;
        let edge = text_learning::candidate_edge(&code, read);
        let Edge::Output {
            value, destination, ..
        } = edge
        else {
            return None;
        };
        let register = edge.committed_selector()?;
        let offset = (writer - address) as usize;
        let bytes = code.bytes.get(offset..)?;
        let instruction = iced_x86::Decoder::with_ip(
            32,
            bytes,
            u64::from(writer),
            iced_x86::DecoderOptions::NONE,
        )
        .decode();
        let bytes = bytes.get(..instruction.len())?.to_vec();
        let request = Request {
            id: 0,
            image: Some((base, size)),
            rva: writer_rva,
            bytes,
            dependency: Some(Dependency {
                address,
                bytes: code.bytes.clone().into(),
                backing: None,
            }),
            timing: Timing::Outputs,
            spans: [None; 2],
        };
        Some((
            writer,
            Self {
                instance,
                code,
                edge,
                request,
                path,
                saved: candidate,
                probe: StartupProbe {
                    register,
                    destination,
                    width: value.width,
                },
            },
        ))
    }

    pub fn retire(&self) {
        Directory::retire(&self.path, self.saved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adv_machine::{Clock, HostFn, Resolver, layout::PARK_ADDR};

    struct Empty;

    impl Resolver for Empty {
        fn provides(&self, _: &str) -> bool {
            false
        }

        fn host_fn(&self, _: &str, _: &str) -> Option<HostFn> {
            None
        }
    }

    // spec: WINE-UNIX-14
    #[test]
    fn changed_upstream_bytes_prevent_binding_a_local_writer() {
        let mut machine = Machine::new(
            adv_cpu::Cpu::new(PARK_ADDR, false).unwrap(),
            Empty,
            Clock::virtual_time(),
        )
        .unwrap();
        let base = machine
            .sys
            .vm
            .alloc(&mut machine.cpu, 4096, Prot::RW)
            .unwrap();
        let bytes = [0x90, 0x8b, 0x04, 0x8e, 0x89, 0x07];
        machine.cpu.write(base, &bytes).unwrap();
        machine.cpu.protect(base, 4096, Prot::RX).unwrap();
        let code = WriterCode {
            base,
            writer: base + 4,
            bytes: bytes.into(),
        };
        let candidate = Candidate::new(&code, base + 1);
        let image = (base, 4096, 2);
        let (pc, early) = Early::bind(&machine, image, 4, candidate, PathBuf::new()).unwrap();
        assert_eq!(pc, base + 4);
        assert_eq!(early.probe.register.index, 1);
        machine.cpu.write(base, &[0x41]).unwrap();
        assert!(Early::bind(&machine, image, 4, candidate, PathBuf::new()).is_none());
    }
}
