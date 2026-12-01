//! GigaAM-Multilingual-v2 на ONNX Runtime.
//!
//! Слой отвечает за фундамент движка: разбор и проверку пакета модели
//! ([`manifest`]), общие веса графов в CUDA-памяти ([`weights`]), кэш
//! оптимизированных графов ([`cache`]) и создание сессий ([`sessions`]).

// `realfft` нужен мел-фронтенду движка (следующая задача).
use realfft as _;

pub mod cache;
pub mod manifest;
pub mod sessions;
pub mod weights;

pub use cache::{CacheKey, CacheOutcome};
pub use manifest::{Manifest, ManifestError};
pub use sessions::{DeviceKind, GraphSet, LoadError, build_graphs};
pub use weights::SharedWeights;
