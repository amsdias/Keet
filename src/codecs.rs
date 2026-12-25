//! Keet's own symphonia registries: the formats and codecs symphonia was
//! built with, plus Keet's (the DSD reader and decoder, `dsd`). Every place
//! that opens or decodes audio goes through these two — a file type one place
//! knew and another did not would open in the playlist and fail to play, or
//! play and show no tags.

use std::sync::OnceLock;

use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::formats::probe::Probe;

/// The probe: every format and metadata reader Keet reads.
pub fn probe() -> &'static Probe {
    static PROBE: OnceLock<Probe> = OnceLock::new();
    PROBE.get_or_init(|| {
        let mut probe = Probe::default();
        symphonia::default::register_enabled_formats(&mut probe);
        probe.register_format::<crate::dsd::dsf::DsfReader<'_>>();
        probe.register_format::<crate::dsd::dff::DffReader<'_>>();
        #[cfg(test)]
        probe.register_format::<crate::dsd::crasher::Crasher<'_>>();
        probe
    })
}

/// The codec registry: every audio decoder Keet decodes with.
pub fn codecs() -> &'static CodecRegistry {
    static CODECS: OnceLock<CodecRegistry> = OnceLock::new();
    CODECS.get_or_init(|| {
        let mut codecs = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut codecs);
        codecs.register_audio_decoder::<crate::dsd::decoder::DsdDecoder>();
        codecs
    })
}
