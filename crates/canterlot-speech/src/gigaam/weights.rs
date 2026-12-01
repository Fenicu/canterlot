//! Общие веса графов: один CUDA-буфер на тензор и `OrtValue` поверх него.
//!
//! Веса пакета лежат в одном выровненном `weights.bin`. Файл отображается в
//! память, каждый уникальный тензор один раз копируется в собственный
//! CUDA-буфер приложения, после чего файл отображается обратно. Буфер
//! оборачивается в `OrtValue` с информацией о памяти CUDA и добавляется в
//! сессии под локальным именем графа.
//!
//! Владение: `SharedWeights` держит значения, буферы и саму библиотеку CUDA
//! Runtime. Каждый буфер тоже держит `Arc` на Runtime, поэтому `dlclose` не
//! может опередить `cudaFree`. Наружу ни значения, ни сессии не отдаются:
//! сессии строит `GraphSet`, который держит их вместе с весами, и сессия не
//! переживает свои веса.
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

/// Операции CUDA Runtime, которые нужны весам.
///
/// Отдельный типаж — шов для тестов: порядок освобождения буферов и
/// библиотеки проверяется без видеокарты.
trait Cuda: Send + Sync {
    /// `cudaMalloc`
    fn malloc(&self, bytes: usize) -> Result<*mut c_void, String>;
    /// `cudaMemcpy` host→device
    fn copy_host_to_device(&self, dst: *mut c_void, src: &[u8]) -> Result<(), String>;
    /// `cudaFree`
    fn free(&self, ptr: *mut c_void);
    /// Текст ошибки по коду `cudaError_t`.
    fn error(&self, code: c_int) -> String;
}

/// CUDA-буфер приложения. Освобождается после значений, но раньше Runtime:
/// буфер держит `Arc` на библиотеку, из которой взят `cudaFree`.
struct DeviceBuffer {
    ptr: *mut c_void,
    runtime: Arc<dyn Cuda>,
}

unsafe impl Send for DeviceBuffer {}
unsafe impl Sync for DeviceBuffer {}

impl Drop for DeviceBuffer {
    fn drop(&mut self) {
        self.runtime.free(self.ptr);
    }
}

/// CUDA Runtime, загруженный при первом обращении.
struct Cudart {
    handle: *mut c_void,
    // Сигнатуры — из `cuda_runtime_api.h` CUDA 12:
    // cudaError_t cudaMalloc(void **devPtr, size_t size);
    malloc: unsafe extern "C" fn(*mut *mut c_void, usize) -> c_int,
    // cudaError_t cudaMemcpy(void *dst, const void *src, size_t count,
    //                        enum cudaMemcpyKind kind);
    memcpy: unsafe extern "C" fn(*mut c_void, *const c_void, usize, c_int) -> c_int,
    // cudaError_t cudaFree(void *devPtr);
    free: unsafe extern "C" fn(*mut c_void) -> c_int,
    // const char *cudaGetErrorString(cudaError_t error);
    last_error: unsafe extern "C" fn(c_int) -> *const c_char,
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
                // SAFETY: сигнатуры совпадают с cuda_runtime_api.h CUDA 12.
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
                        std::mem::transmute::<
                            *mut c_void,
                            unsafe extern "C" fn(c_int) -> *const c_char,
                        >(resolve("cudaGetErrorString")?)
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
}

impl Cuda for Cudart {
    fn malloc(&self, bytes: usize) -> Result<*mut c_void, String> {
        let mut ptr = ptr::null_mut();
        let status = unsafe { (self.malloc)(&mut ptr, bytes) };
        if status != 0 {
            return Err(self.error(status));
        }
        Ok(ptr)
    }

    fn copy_host_to_device(&self, dst: *mut c_void, src: &[u8]) -> Result<(), String> {
        let status = unsafe {
            (self.memcpy)(
                dst,
                src.as_ptr().cast(),
                src.len(),
                CUDA_MEMCPY_HOST_TO_DEVICE,
            )
        };
        if status != 0 {
            return Err(self.error(status));
        }
        Ok(())
    }

    fn free(&self, ptr: *mut c_void) {
        let status = unsafe { (self.free)(ptr) };
        if status != 0 {
            // Освобождение идёт из `Drop`: вернуть ошибку некуда, только в журнал.
            let message = self.error(status);
            tracing::warn!(
                kind = "cuda_free_failed",
                error = %message,
                "a CUDA buffer was not freed"
            );
        }
    }

    fn error(&self, code: c_int) -> String {
        // `cudaGetErrorString` принимает код ошибки, а не читает последнюю.
        let message = unsafe { (self.last_error)(code) };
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

/// Веса, разделённые всеми сессиями одного набора графов.
///
/// Не отдаются наружу и не отделяются от сессий: набор строит `GraphSet`.
pub(crate) struct SharedWeights {
    /// Значения идут первыми: они должны умереть раньше буферов.
    values: Vec<Arc<DynValue>>,
    names: HashMap<String, Vec<(String, usize)>>,
    #[allow(
        dead_code,
        reason = "владение: освобождаются после значений, до Runtime"
    )]
    buffers: Vec<DeviceBuffer>,
    #[allow(dead_code, reason = "владение: CUDA Runtime живёт дольше буферов")]
    runtime: Arc<dyn Cuda>,
    bytes: u64,
}

impl SharedWeights {
    /// Загрузить уникальные тензоры пакета и разложить их по локальным именам
    /// графов из манифеста.
    ///
    /// `memory_info` — запись о памяти CUDA-аллокатора сессии: ONNX Runtime
    /// сравнивает её при добавлении инициализатора и не делит тензоры между
    /// «разными устройствами».
    pub(crate) fn upload(
        manifest: &Manifest,
        dir: &Path,
        memory_info: &MemoryInfo<'_>,
    ) -> Result<SharedWeights, String> {
        let weights = dir.join(manifest::WEIGHTS_FILE);
        let mapped = MappedFile::open(&weights)?;
        let runtime: Arc<dyn Cuda> = Arc::new(Cudart::load()?);
        let mut uploader = Uploader::new(runtime, mapped, OrtValueFactory { memory_info });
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
        for (init, index) in manifest.initializers.iter().zip(by_index) {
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
    pub(crate) fn upload_cached(
        dir: &Path,
        entry: &CacheEntry,
        memory_info: &MemoryInfo<'_>,
    ) -> Result<SharedWeights, String> {
        let weights = MappedFile::open(&dir.join(manifest::WEIGHTS_FILE))?;
        let extra = MappedFile::open(&entry.extra_path())?;
        let runtime: Arc<dyn Cuda> = Arc::new(Cudart::load()?);
        let mut uploader = Uploader::new(runtime, weights, OrtValueFactory { memory_info });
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
    ///
    /// Вызывается только при построении сессий внутри набора: значение нельзя
    /// отдать наружу, иначе оно переживёт свои буферы.
    pub(crate) fn for_graph(&self, graph: &str) -> Vec<(String, Arc<DynValue>)> {
        match self.names.get(graph) {
            Some(items) => items
                .iter()
                .map(|(name, index)| (name.clone(), Arc::clone(&self.values[*index])))
                .collect(),
            None => Vec::new(),
        }
    }

    pub(crate) fn count(&self) -> usize {
        self.values.len()
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }
}

/// Упаковка CUDA-буфера в значение. В тестах подменяется, чтобы проверять
/// порядок освобождения без ONNX Runtime.
trait ValueFactory {
    type Value;

    fn wrap(
        &self,
        ptr: *mut c_void,
        len: usize,
        dtype: &str,
        shape: &[i64],
    ) -> Result<Self::Value, String>;
}

/// Настоящее значение ONNX Runtime поверх буфера приложения.
struct OrtValueFactory<'m> {
    memory_info: &'m MemoryInfo<'m>,
}

impl ValueFactory for OrtValueFactory<'_> {
    type Value = DynValue;

    fn wrap(
        &self,
        ptr: *mut c_void,
        len: usize,
        dtype: &str,
        shape: &[i64],
    ) -> Result<DynValue, String> {
        device_value(ptr, len, shape, dtype, self.memory_info)
    }
}

/// Накопитель загруженных буферов и значений.
///
/// Поля объявлены в порядке освобождения: значения, буферы, Runtime. Буферы
/// дополнительно держат `Arc` на Runtime, поэтому порядок соблюдается, даже
/// если поля когда-нибудь переставят.
struct Uploader<F: ValueFactory> {
    values: Vec<Arc<F::Value>>,
    buffers: Vec<DeviceBuffer>,
    bytes: u64,
    runtime: Arc<dyn Cuda>,
    weights: MappedFile,
    extra: Option<MappedFile>,
    factory: F,
}

impl<F: ValueFactory> Uploader<F> {
    fn new(runtime: Arc<dyn Cuda>, weights: MappedFile, factory: F) -> Uploader<F> {
        Uploader {
            values: Vec::new(),
            buffers: Vec::new(),
            bytes: 0,
            runtime,
            weights,
            extra: None,
            factory,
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
        let (buffer, value) = upload_one(&self.runtime, &self.factory, dtype, shape, bytes)?;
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
            &self.factory,
            &item.dtype,
            &item.shape,
            bytes,
        )?;
        self.values.push(Arc::new(value));
        self.buffers.push(buffer);
        self.bytes += len as u64;
        Ok(self.values.len() - 1)
    }

    /// Собрать веса; вызывается только с настоящей фабрикой значений.
    fn finish(self, names: HashMap<String, Vec<(String, usize)>>) -> SharedWeights
    where
        F: ValueFactory<Value = DynValue>,
    {
        SharedWeights {
            values: self.values,
            names,
            buffers: self.buffers,
            runtime: self.runtime,
            bytes: self.bytes,
        }
    }
}

/// Скопировать тензор в новый CUDA-буфер и обернуть его в значение.
fn upload_one<F: ValueFactory>(
    runtime: &Arc<dyn Cuda>,
    factory: &F,
    dtype: &str,
    shape: &[i64],
    bytes: &[u8],
) -> Result<(DeviceBuffer, F::Value), String> {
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
    let ptr = runtime.malloc(bytes.len())?;
    if let Err(e) = runtime.copy_host_to_device(ptr, bytes) {
        runtime.free(ptr);
        return Err(e);
    }
    let value = match factory.wrap(ptr, bytes.len(), dtype, shape) {
        Ok(value) => value,
        Err(e) => {
            runtime.free(ptr);
            return Err(e);
        }
    };
    Ok((
        DeviceBuffer {
            ptr,
            runtime: Arc::clone(runtime),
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;

    /// Журнал освобождения в порядке событий.
    #[derive(Default)]
    struct Log(Mutex<Vec<&'static str>>);

    impl Log {
        fn push(&self, event: &'static str) {
            self.0.lock().unwrap().push(event);
        }

        fn entries(&self) -> Vec<&'static str> {
            self.0.lock().unwrap().clone()
        }
    }

    /// CUDA Runtime без видеокарты: только журнал вызовов.
    struct FakeCuda {
        log: Arc<Log>,
    }

    impl Cuda for FakeCuda {
        fn malloc(&self, _bytes: usize) -> Result<*mut c_void, String> {
            self.log.push("malloc");
            Ok(NonNull::<c_void>::dangling().as_ptr())
        }

        fn copy_host_to_device(&self, _dst: *mut c_void, _src: &[u8]) -> Result<(), String> {
            self.log.push("copy");
            Ok(())
        }

        fn free(&self, _ptr: *mut c_void) {
            self.log.push("free");
        }

        fn error(&self, code: c_int) -> String {
            format!("cuda error {code}")
        }
    }

    impl Drop for FakeCuda {
        fn drop(&mut self) {
            self.log.push("runtime_drop");
        }
    }

    /// Значение, которое отмечает своё освобождение.
    struct TrackedValue(Arc<Log>);

    impl Drop for TrackedValue {
        fn drop(&mut self) {
            self.0.push("value_drop");
        }
    }

    struct TrackedFactory(Arc<Log>);

    impl ValueFactory for TrackedFactory {
        type Value = TrackedValue;

        fn wrap(
            &self,
            _ptr: *mut c_void,
            _len: usize,
            _dtype: &str,
            _shape: &[i64],
        ) -> Result<TrackedValue, String> {
            Ok(TrackedValue(Arc::clone(&self.0)))
        }
    }

    static SEEN_CODE: AtomicI32 = AtomicI32::new(0);
    static ERROR_TEXT: &[u8] = b"invalid argument\0";

    unsafe extern "C" fn record_error(code: c_int) -> *const c_char {
        SEEN_CODE.store(code, Ordering::SeqCst);
        ERROR_TEXT.as_ptr().cast()
    }

    unsafe extern "C" fn unused_malloc(_: *mut *mut c_void, _: usize) -> c_int {
        unreachable!("the fake never allocates")
    }

    unsafe extern "C" fn unused_memcpy(
        _: *mut c_void,
        _: *const c_void,
        _: usize,
        _: c_int,
    ) -> c_int {
        unreachable!("the fake never copies")
    }

    unsafe extern "C" fn unused_free(_: *mut c_void) -> c_int {
        unreachable!("the fake never frees")
    }

    /// `cudaGetErrorString` принимает `cudaError_t`; без аргумента это UB.
    #[test]
    fn cuda_error_string_takes_the_error_code() {
        let runtime = Cudart {
            handle: ptr::null_mut(),
            malloc: unused_malloc,
            memcpy: unused_memcpy,
            free: unused_free,
            last_error: record_error,
        };
        let text = Cuda::error(&runtime, 1);
        assert_eq!(SEEN_CODE.load(Ordering::SeqCst), 1, "code was not passed");
        assert!(text.contains("cuda error 1"), "{text}");
        assert!(text.contains("invalid argument"), "{text}");
    }

    /// Сбой после удачной загрузки: буферы освобождаются до `dlclose`.
    #[test]
    fn failed_upload_frees_buffers_before_the_runtime() {
        let log = Arc::new(Log::default());
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), vec![0u8; 64]).unwrap();
        let mapped = MappedFile::open(file.path()).unwrap();
        let runtime: Arc<dyn Cuda> = Arc::new(FakeCuda {
            log: Arc::clone(&log),
        });
        let mut uploader = Uploader::new(runtime, mapped, TrackedFactory(Arc::clone(&log)));
        uploader
            .upload(DTYPE_FLOAT32, &[4], 0, 16)
            .expect("the first upload succeeds");
        // Второй тензор выходит за конец файла: загрузка срывается уже после
        // того, как первый буфер и значение заняли память.
        assert!(uploader.upload(DTYPE_FLOAT32, &[4], 48, 32).is_err());
        drop(uploader);
        assert_eq!(
            log.entries(),
            ["malloc", "copy", "value_drop", "free", "runtime_drop"],
        );
    }
}
