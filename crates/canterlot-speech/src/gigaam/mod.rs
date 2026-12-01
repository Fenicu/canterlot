//! GigaAM-Multilingual-v2 на ONNX Runtime.
//!
//! Слой отвечает за движок целиком: разбор и проверку пакета модели
//! ([`manifest`]), общие веса графов в CUDA-памяти ([`weights`]), кэш
//! оптимизированных графов ([`cache`]), создание сессий ([`sessions`]),
//! мел-фронтенд ([`mel`]), жадный RNN-T ([`rnnt`]), словарь ([`vocab`]),
//! потоковый проход ([`stream`]) и загрузку с выбором устройства ([`engine`]).

pub mod cache;
pub mod engine;
pub mod manifest;
pub mod mel;
pub mod rnnt;
pub mod sessions;
pub mod stream;
pub mod vocab;
pub mod weights;

pub use cache::{CacheKey, CacheOutcome};
pub use engine::{GigaAsr, GigaLoader, verified_models};
pub use manifest::{Manifest, ManifestError};
pub use mel::MelFrontend;
pub use rnnt::Token;
pub use sessions::{DeviceKind, GraphSet, LoadError, build_graphs};
pub use stream::GigaStream;
pub use vocab::Vocab;
pub use weights::SharedWeights;
