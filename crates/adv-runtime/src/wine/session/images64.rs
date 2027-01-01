//! The DLLs that the guest's loader maps, for what the shell keeps per image.
use super::Session64;
use adv_cpu::AotImage;

/// A PE32+ image at its live base, which relocation may have moved.
pub struct MappedImage64 {
    /// Which mapping this is. See [`Session64::image_mapping`].
    pub mapping: u64,
    pub base: u64,
    /// The file's bytes, before relocation and import binding.
    pub bytes: Vec<u8>,
}

impl MappedImage64 {
    /// SHA-256 of the whole file. Large images take milliseconds.
    pub fn identity(&self) -> [u8; 32] {
        AotImage::identity(&self.bytes)
    }
}

pub type ImageObserver64 = Box<dyn FnMut(MappedImage64)>;

impl Session64 {
    /// Use the exact bytes that produced this mapping, including ntdll.
    pub(super) fn image_loaded(&mut self, base: u64, bytes: Vec<u8>) {
        if let Some(observer) = &mut self.image_observer
            && let Some(view) = self.process.images.view(adv_cpu::GuestVa(base))
        {
            observer(MappedImage64 {
                mapping: view.mapping,
                base,
                bytes,
            });
        }
    }

    /// The mapping that lives at `base`. Another image, or the same file
    /// loaded again, has another number.
    pub fn image_mapping(&self, base: u64) -> Option<u64> {
        let view = self.process.images.view(adv_cpu::GuestVa(base))?;
        Some(view.mapping)
    }

    /// Spend one bounded step, between two runs, on translating addresses that
    /// an earlier run reached. They are hints, so an address without code is
    /// skipped. Return whether another step has work left.
    pub fn prepare_entries(&mut self, next: impl FnMut() -> Option<u64>) -> bool {
        self.machine.prepare_entries(next)
    }

    /// What became of the prepared entries whose addresses are in `within`.
    pub fn prepared_entries(&self, within: std::ops::Range<u64>) -> adv_cpu::amd64::Prepared {
        self.machine.prepared_entries(within)
    }
}
