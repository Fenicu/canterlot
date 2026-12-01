//! Общие веса графов: один CUDA-буфер на тензор и `OrtValue` поверх него.
//!
//! Веса пакета лежат в одном выровненном `weights.bin`. Файл отображается в
//! память, каждый уникальный тензор один раз копируется в собственный
//! CUDA-буфер приложения, после чего файл отображается обратно. Буфер
//! оборачивается в `OrtValue` с информацией о памяти CUDA и добавляется в
//! сессии под локальным именем графа.
//!
//! Владение: `SharedWeights` держит и буферы, и значения. Сессии получают
//! `Arc<DynValue>` и живут меньше — при уничтожении набора графов сначала
//! освобождаются значения, затем буферы.
//!
//! Здесь единственное место с сырым `ort::sys`: `CreateTensorWithDataAsOrtValue`
//! не имеет безопасной обёртки, потому что буфер принадлежит приложению.
//! `cudaMalloc`/`cudaMemcpy` берутся из уже загруженной библиотеки CUDA
//! Runtime через `dlopen`, без компоновки на этапе сборки.

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::ptr::{self, NonNull};
use std::sync::Arc;

use ort::AsPointer;
use ort::memory::{Allocator, MemoryInfo};
use ort::sys::{self, ONNXTensorElementDataType};
use ort::value::{DynValue, Value};

use super::cache::{self, CacheEntry, InitializerRef};
use super::manifest::{self, DTYPE_FLOAT16, DTYPE_FLOAT32, Manifest};

/// CUDA-буфер приложения. Освобождается после значений.
struct DeviceBuffer {
    ptr: *mut c_void,
    free: unsafe extern "C" fn(*mut c_void) -> c_int,
}

unsafe impl Send for DeviceBuffer {}
unsafe impl Sync for DeviceBuffer {}

impl Drop for DeviceBuffer {
    fn drop(&mut self) {
        // Буфер освобождается раньше RT: поле `runtime` объявлено последним.
        unsafe { (self.free)(self.ptr) };
    }
}

/// CUDA Runtime, загруженный при первом обращении.
struct Cudart {
    handle: *mut c_void,
    malloc: unsafe extern "C" fn(*mut *mut c_void, usize) -> c_int,
    memcpy: unsafe extern "C" fn(*mut c_void, *const c_void, usize, c_int) -> c_int,
    free: unsafe extern "C" fn(*mut c_void) -> c_int,
    last_error: unsafe extern "C" fn() -> *const c_char,
}

// Указатели на функции CUDA Runtime потокобезопасны; состояние буферов
// принадлежит владельцу.
unsafe impl Send for Cudart {}
unsafe impl Sync for Cudart {}

const CUDA_MEMCPY_HOST_TO_DEVICE: c_int = 1;

impl Drop for Cudart {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { libc::dlclose(self.handle) };
        }
    }
}

impl Cudart {
    fn load() -> Result<Cudart, String> {
        let mut last = String::new();
        for name in ["libcudart.so.12", "libcudart.so"] {
            let Ok(name) = CString::new(name) else {
                continue;
            };
            let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if handle.is_null() {
                last = format!("{name:?}: {name:?} is not loadable");
                continue;
            }
            let resolve = |symbol: &str| -> Result<*mut c_void, String> {
                let symbol = CString::new(symbol).expect("symbol names are static");
                let ptr = unsafe { libc::dlsym(handle, symbol.as_ptr()) };
                if ptr.is_null() {
                    unsafe { libc::dlclose(handle) };
                    Err(format!("CUDA Runtime has no {symbol:?}"))
                } else {
                    Ok(ptr)
                }
            };
            let ok = (|| -> Result<Cudart, String> {
                // SAFETY: сигнатуры совпадают с cuda_runtime_api.h.
                Ok(Cudart {
                    handle,
                    malloc: unsafe {
                        std::mem::transmute::<
                            *mut c_void,
                            unsafe extern "C" fn(*mut *mut c_void, usize) -> c_int,
                        >(resolve("cudaMalloc")?)
                    },
                    memcpy: unsafe {
                        std::mem::transmute::<
                            *mut c_void,
                            unsafe extern "C" fn(*mut c_void, *const c_void, usize, c_int) -> c_int,
                        >(resolve("cudaMemcpy")?)
                    },
                    free: unsafe {
                        std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void) -> c_int>(
                            resolve("cudaFree")?,
                        )
                    },
                    last_error: unsafe {
                        std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> *const c_char>(
                            resolve("cudaGetErrorString")?,
                        )
                    },
                })
            })();
            match ok {
                Ok(runtime) => return Ok(runtime),
                Err(e) => last = e,
            }
        }
        Err(format!("CUDA Runtime is not available: {last}"))
    }

    fn error(&self, code: c_int) -> String {
        let message = unsafe { (self.last_error)() };
        if message.is_null() {
            format!("cuda error {code}")
        } else {
            let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
            format!("cuda error {code}: {text}")
        }
    }
}

/// Отображённый в память файл весов.
struct MappedFile {
    ptr: *mut c_void,
    len: usize,
}

impl MappedFile {
    fn open(path: &Path) -> Result<MappedFile, String> {
        let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let len = file
            .metadata()
            .map_err(|e| format!("{}: {e}", path.display()))?
            .len() as usize;
        if len == 0 {
            // Пустой extra.bin — норма: оптимизатор ничего не добавил.
            return Ok(MappedFile {
                ptr: ptr::null_mut(),
                len: 0,
            });
        }
        use std::os::unix::io::AsRawFd;
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(format!(
                "{}: mmap failed: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(MappedFile { ptr, len })
    }

    fn bytes(&self) -> &[u8] {
        if self.len == 0 {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        if self.len != 0 {
            unsafe { libc::munmap(self.ptr, self.len) };
        }
    }
}

/// Веса, разделённые всеми сессиями.
pub struct SharedWeights {
    /// Значения идут первыми: они должны умереть раньше буферов.
    values: Vec<Arc<DynValue>>,
    names: HashMap<String, Vec<(String, usize)>>,
    #[allow(dead_code, reason = "владение: освобождается после значений")]
    buffers: Vec<DeviceBuffer>,
    #[allow(dead_code, reason = "владение: CUDA Runtime живёт дольше буферов")]
    runtime: Cudart,
    bytes: u64,
}

impl SharedWeights {
    /// Загрузить уникальные тензоры пакета и разложить их по локальным именам
    /// графов из манифеста.
    ///
    /// `memory_info` — запись о памяти CUDA-аллокатора сессии: ONNX Runtime
    /// сравнивает её при добавлении инициализатора и не делит тензоры между
    /// «разными устройствами».
    pub fn upload(
        manifest: &Manifest,
        dir: &Path,
        memory_info: &MemoryInfo<'_>,
    ) -> Result<SharedWeights, String> {
        let weights = dir.join(manifest::WEIGHTS_FILE);
        let mapped = MappedFile::open(&weights)?;
        let runtime = Cudart::load()?;
        let mut uploader = Uploader::new(runtime, mapped, memory_info);
        let mut loaded: HashMap<(u64, u64), usize> = HashMap::new();
        let mut by_index = Vec::with_capacity(manifest.initializers.len());
        for init in &manifest.initializers {
            let key = (init.offset, init.length);
            let index = match loaded.get(&key) {
                Some(index) => *index,
                None => {
                    let offset = usize::try_from(init.offset)
                        .map_err(|_| "offset does not fit".to_string())?;
                    let len = usize::try_from(init.length)
                        .map_err(|_| "length does not fit".to_string())?;
                    let index = uploader.upload(&init.dtype, &init.shape, offset, len)?;
                    loaded.insert(key, index);
                    index
                }
            };
            by_index.push(index);
        }
        let mut names: HashMap<String, Vec<(String, usize)>> = HashMap::new();
        for (init, index) in manifest.initializers.iter().zip(by_index.clone()) {
            for (graph, local) in &init.names {
                names
                    .entry(graph.clone())
                    .or_default()
                    .push((local.clone(), index));
            }
        }
        Ok(uploader.finish(names))
    }

    /// Загрузить веса по таблице кэша: общие тензоры из `weights.bin` пакета и
    /// добавленные оптимизатором из `extra.bin` кэша.
    pub fn upload_cached(
        dir: &Path,
        entry: &CacheEntry,
        memory_info: &MemoryInfo<'_>,
    ) -> Result<SharedWeights, String> {
        let weights = MappedFile::open(&dir.join(manifest::WEIGHTS_FILE))?;
        let extra = MappedFile::open(&entry.extra_path())?;
        let runtime = Cudart::load()?;
        let mut uploader = Uploader::new(runtime, weights, memory_info);
        uploader.extra = Some(extra);
        let mut slots: HashMap<(String, u64, u64), usize> = HashMap::new();
        let mut names: HashMap<String, Vec<(String, usize)>> = HashMap::new();
        for (graph, refs) in &entry.initializers.graphs {
            for item in refs {
                let key = (item.file.clone(), item.offset, item.length);
                let index = match slots.get(&key) {
                    Some(index) => *index,
                    None => {
                        let index = uploader.upload_ref(item)?;
                        slots.insert(key, index);
                        index
                    }
                };
                names
                    .entry(graph.clone())
                    .or_default()
                    .push((item.name.clone(), index));
            }
        }
        Ok(uploader.finish(names))
    }

    /// Пары «локальное имя графа, значение» для добавления в сессию.
    pub fn for_graph(&self, graph: &str) -> Vec<(String, Arc<DynValue>)> {
        match self.names.get(graph) {
            Some(items) => items
                .iter()
                .map(|(name, index)| (name.clone(), Arc::clone(&self.values[*index])))
                .collect(),
            None => Vec::new(),
        }
    }

    pub fn count(&self) -> usize {
        self.values.len()
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

/// Накопитель загруженных значений.
struct Uploader<'m> {
    runtime: Cudart,
    weights: MappedFile,
    memory_info: &'m MemoryInfo<'m>,
    extra: Option<MappedFile>,
    values: Vec<Arc<DynValue>>,
    buffers: Vec<DeviceBuffer>,
    bytes: u64,
}

impl<'m> Uploader<'m> {
    fn new(runtime: Cudart, weights: MappedFile, memory_info: &'m MemoryInfo<'m>) -> Uploader<'m> {
        Uploader {
            runtime,
            weights,
            memory_info,
            extra: None,
            values: Vec::new(),
            buffers: Vec::new(),
            bytes: 0,
        }
    }

    fn upload(
        &mut self,
        dtype: &str,
        shape: &[i64],
        offset: usize,
        len: usize,
    ) -> Result<usize, String> {
        let end = offset
            .checked_add(len)
            .filter(|end| *end <= self.weights.len)
            .ok_or_else(|| format!("tensor at {offset}+{len} is outside weights.bin"))?;
        let bytes = &self.weights.bytes()[offset..end];
        let (buffer, value) = upload_one(&self.runtime, self.memory_info, dtype, shape, bytes)?;
        self.values.push(Arc::new(value));
        self.buffers.push(buffer);
        self.bytes += len as u64;
        Ok(self.values.len() - 1)
    }

    fn upload_ref(&mut self, item: &InitializerRef) -> Result<usize, String> {
        let source = match item.file.as_str() {
            cache::WEIGHTS_LINK => &self.weights,
            cache::EXTRA_FILE => self
                .extra
                .as_ref()
                .ok_or_else(|| format!("initializer {} needs extra.bin", item.name))?,
            other => return Err(format!("initializer {} reads {other}", item.name)),
        };
        let offset = usize::try_from(item.offset).map_err(|_| "offset does not fit".to_string())?;
        let len = usize::try_from(item.length).map_err(|_| "length does not fit".to_string())?;
        let end = offset
            .checked_add(len)
            .filter(|end| *end <= source.len)
            .ok_or_else(|| format!("initializer {} is outside {}", item.name, item.file))?;
        let bytes = &source.bytes()[offset..end];
        let (buffer, value) = upload_one(
            &self.runtime,
            self.memory_info,
            &item.dtype,
            &item.shape,
            bytes,
        )?;
        self.values.push(Arc::new(value));
        self.buffers.push(buffer);
        self.bytes += len as u64;
        Ok(self.values.len() - 1)
    }

    fn finish(self, names: HashMap<String, Vec<(String, usize)>>) -> SharedWeights {
        SharedWeights {
            values: self.values,
            names,
            buffers: self.buffers,
            runtime: self.runtime,
            bytes: self.bytes,
        }
    }
}

/// Скопировать тензор в новый CUDA-буфер и обернуть его в `OrtValue`.
fn upload_one(
    runtime: &Cudart,
    memory_info: &MemoryInfo<'_>,
    dtype: &str,
    shape: &[i64],
    bytes: &[u8],
) -> Result<(DeviceBuffer, DynValue), String> {
    let element =
        manifest::element_size(dtype).ok_or_else(|| format!("unsupported dtype {dtype}"))?;
    let count: u64 = shape
        .iter()
        .try_fold(1u64, |acc, dim| {
            u64::try_from(*dim)
                .ok()
                .and_then(|dim| acc.checked_mul(dim))
        })
        .ok_or_else(|| "shape overflows".to_string())?;
    if count * element != bytes.len() as u64 {
        return Err(format!(
            "shape {shape:?} does not need {} bytes of {dtype}",
            bytes.len()
        ));
    }
    let mut ptr = ptr::null_mut();
    let status = unsafe { (runtime.malloc)(&mut ptr, bytes.len()) };
    if status != 0 {
        return Err(runtime.error(status));
    }
    let status = unsafe {
        (runtime.memcpy)(
            ptr,
            bytes.as_ptr().cast(),
            bytes.len(),
            CUDA_MEMCPY_HOST_TO_DEVICE,
        )
    };
    if status != 0 {
        unsafe { (runtime.free)(ptr) };
        return Err(runtime.error(status));
    }
    let value = match device_value(ptr, bytes.len(), shape, dtype, memory_info) {
        Ok(value) => value,
        Err(e) => {
            unsafe { (runtime.free)(ptr) };
            return Err(e);
        }
    };
    Ok((
        DeviceBuffer {
            ptr,
            free: runtime.free,
        },
        value,
    ))
}

/// Обернуть чужой CUDA-буфер в `OrtValue`.
fn device_value(
    ptr: *mut c_void,
    len: usize,
    shape: &[i64],
    dtype: &str,
    memory_info: &MemoryInfo<'_>,
) -> Result<DynValue, String> {
    let api = ort::api();
    let element = match dtype {
        DTYPE_FLOAT16 => ONNXTensorElementDataType::ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT16,
        DTYPE_FLOAT32 => ONNXTensorElementDataType::ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT,
        other => return Err(format!("unsupported dtype {other}")),
    };
    let mut value: *mut sys::OrtValue = ptr::null_mut();
    let status = unsafe {
        (api.CreateTensorWithDataAsOrtValue)(
            memory_info.ptr(),
            ptr,
            len,
            shape.as_ptr(),
            shape.len(),
            element,
            &mut value,
        )
    };
    if let Some(message) = status_error(status) {
        return Err(format!("CUDA tensor: {message}"));
    }
    let ptr = NonNull::new(value).ok_or_else(|| "CUDA tensor: no value".to_string())?;
    // Данные принадлежат приложению: ORT освободит только сам OrtValue.
    // Аллокатор нужен `from_ptr` формально; данные он не трогает.
    Ok(unsafe { Value::from_ptr(ptr, Some(&Allocator::default())) })
}

fn status_error(status: sys::OrtStatusPtr) -> Option<String> {
    if status.0.is_null() {
        return None;
    }
    let api = ort::api();
    let message = unsafe { (api.GetErrorMessage)(status.0) };
    let text = if message.is_null() {
        "unknown ONNX Runtime error".to_string()
    } else {
        unsafe { CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned()
    };
    unsafe { (api.ReleaseStatus)(status.0) };
    Some(text)
}

/// Версия загруженной ONNX Runtime, например `1.23.2`.
///
/// Библиотека уже загружена `ort`; `dlopen` по тому же пути возвращает её же
/// дескриптор, и версию даёт `OrtGetApiBase` оттуда же.
pub fn runtime_version(library: &Path) -> Option<String> {
    let path = CString::new(library.as_os_str().as_encoded_bytes()).ok()?;
    let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() {
        return None;
    }
    // Дескриптор не закрываем: библиотека принадлежит `ort` и живёт до конца.
    let symbol = CString::new("OrtGetApiBase").ok()?;
    let getter = unsafe { libc::dlsym(handle, symbol.as_ptr()) };
    if getter.is_null() {
        return None;
    }
    let getter: unsafe extern "C" fn() -> *const sys::OrtApiBase =
        unsafe { std::mem::transmute(getter) };
    let base = unsafe { getter() };
    if base.is_null() {
        return None;
    }
    let raw = unsafe { ((*base).GetVersionString)() };
    if raw.is_null() {
        return None;
    }
    Some(
        unsafe { CStr::from_ptr(raw) }
            .to_string_lossy()
            .into_owned(),
    )
}
