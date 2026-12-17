//! PCM staging spools, WAV/FLAC/MP3 encoders, tag writers, independent decode verification, and CUE sheets.

pub mod analysis;
pub mod cue;
pub mod encoder;
pub mod flac;
pub mod mp3;
pub mod spool;
pub mod verify;
pub mod wav;

pub use analysis::{
    AdviceSpan, ListeningAdviceReport, StreamingListeningAnalyzer,
    analyze_lossless_file_listening_advice, format_peak_percent,
};

pub use cue::{CueTrackEntry, ParsedCueTrack, generate_per_file_cue, parse_and_validate_cue};
pub use encoder::{AudioCodec, Encoder, Mp3Preset, StagedFile, TrackTags, hash_file_sha256};
pub use flac::FlacEncoder;
pub use mp3::{Mp3Encoder, build_id3v24_tag};
pub use spool::{AudioError, PcmSpool};
pub use verify::{
    DecodedVerification, decode_and_hash_lossless, recheck_lossless_artifact,
    stream_decode_lossless_frames, verify_lossless_against_source, verify_mp3_derivative,
};
pub use wav::WavEncoder;
