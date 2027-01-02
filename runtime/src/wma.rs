// SPDX-License-Identifier: AGPL-3.0-only

//! Windows Media Audio, versions 1 and 2. Symphonia has no part for it, so its
//! container (`asf.rs`) and its decoder (`decoder.rs`) are here, and take their
//! places beside Symphonia's own.

mod asf;
mod decoder;
mod tables;

use std::sync::LazyLock;

use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::formats::probe::Probe;

#[cfg(test)]
pub(crate) use decoder::tests::{WAYS, made};

/// Every container that can be opened.
pub static CONTAINERS: LazyLock<Probe> = LazyLock::new(|| {
    let mut probe = Probe::default();
    symphonia::default::register_enabled_formats(&mut probe);
    probe.register_format::<asf::AsfReader<'_>>();
    probe
});

/// Every codec that can be played.
pub static CODECS: LazyLock<CodecRegistry> = LazyLock::new(|| {
    let mut codecs = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut codecs);
    codecs.register_audio_decoder::<decoder::WmaDecoder>();
    codecs
});
