//! Navidrome's own reader as a test oracle: go-taglib's `taglib.wasm` (TagLib 2.3.2) run under
//! wasmtime and called as go-taglib calls it (stream mode, the fast read style, one instance per
//! file). Test builds only; no Octo build ships it.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::OnceLock;

use sha2::{Digest, Sha256};
use wasmtime::{Caller, Engine, Extern, ExternType, Linker, Memory, Module, Store, Val};

use super::{TaglibFormat, TaglibProperties, TaglibRead};
use crate::read::ReadSeek;

pub(crate) const ORACLE_WASM_SHA256: &str =
    "9900c7fc8c4e42b8e9436e649909f934688aaf7318e4ddf49072082b3b549ec7";

/// The C++ side reads in 32 KB blocks; go-taglib's host serves at most that per call.
const MAX_BLOCK: usize = 32 * 1024;

/// What the stubbed WASI calls answer: no such file descriptor.
const EBADF: i32 = 8;

/// go-taglib's stream ABI: every import the module may have.
const IMPORTS: [(&str, &str); 17] = [
    ("go_io", "stream_read"),
    ("go_io", "stream_seek"),
    ("go_io", "stream_length"),
    ("env", "__cxa_allocate_exception"),
    ("env", "__cxa_throw"),
    ("wasi_snapshot_preview1", "fd_close"),
    ("wasi_snapshot_preview1", "fd_fdstat_get"),
    ("wasi_snapshot_preview1", "fd_fdstat_set_flags"),
    ("wasi_snapshot_preview1", "fd_filestat_set_size"),
    ("wasi_snapshot_preview1", "fd_prestat_get"),
    ("wasi_snapshot_preview1", "fd_prestat_dir_name"),
    ("wasi_snapshot_preview1", "fd_read"),
    ("wasi_snapshot_preview1", "fd_seek"),
    ("wasi_snapshot_preview1", "fd_write"),
    ("wasi_snapshot_preview1", "path_open"),
    ("wasi_snapshot_preview1", "proc_exit"),
    ("wasi_snapshot_preview1", "random_get"),
];

/// The exports the oracle calls.
const EXPORTS: [&str; 8] = [
    "memory",
    "_initialize",
    "malloc",
    "taglib_stream_open",
    "taglib_handle_tags",
    "taglib_handle_raw_tags",
    "taglib_handle_properties",
    "taglib_file_close",
];

struct Host {
    file: Box<dyn ReadSeek>,
    length: u64,
}

pub(crate) struct Oracle {
    engine: Engine,
    module: Module,
    linker: Linker<Host>,
}

/// The oracle over the `taglib.wasm` in `testdata`, compiled once per test process.
pub(crate) fn oracle() -> &'static Oracle {
    static ORACLE: OnceLock<Oracle> = OnceLock::new();
    ORACLE.get_or_init(|| {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/oracle/taglib.wasm");
        let bytes = std::fs::read(&path).expect("testdata holds the oracle's taglib.wasm");
        let sum: String = Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            sum, ORACLE_WASM_SHA256,
            "testdata holds the taglib.wasm Navidrome pins"
        );
        Oracle::from_bytes(&bytes).expect("the oracle loads")
    })
}

/// A file from go-taglib's test files, read by the oracle; `None` when TagLib cannot open it.
pub(crate) fn read_fixture(name: &str) -> Option<TaglibRead> {
    read_path(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/taglib")
            .join(name),
    )
}

/// Any file, read by the oracle under its file name; `None` when TagLib cannot open it.
pub(crate) fn read_path(path: &Path) -> Option<TaglibRead> {
    let file = File::open(path).expect("the file opens");
    let length = file.metadata().expect("the file stats").len();
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("a UTF-8 file name");
    oracle()
        .read(Box::new(file), length, name)
        .expect("the oracle reads without a trap")
}

impl Oracle {
    /// Loads a module, refusing one whose imports or exports are not go-taglib's stream ABI.
    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Oracle, String> {
        let engine = Engine::default();
        let module = Module::new(&engine, bytes).map_err(|e| e.to_string())?;
        let found: BTreeSet<(String, String)> = module
            .imports()
            .map(|import| (import.module().to_owned(), import.name().to_owned()))
            .collect();
        let known: BTreeSet<(String, String)> = IMPORTS
            .iter()
            .map(|(module, name)| ((*module).to_owned(), (*name).to_owned()))
            .collect();
        if found != known {
            return Err(format!(
                "the oracle's imports differ from go-taglib's stream ABI: {found:?}"
            ));
        }
        let exports: BTreeSet<String> = module.exports().map(|e| e.name().to_owned()).collect();
        if let Some(missing) = EXPORTS.iter().find(|name| !exports.contains(**name)) {
            return Err(format!("the oracle has no export {missing}"));
        }
        let mut linker = Linker::new(&engine);
        let imports: Vec<(String, String, ExternType)> = module
            .imports()
            .map(|import| (import.module().to_owned(), import.name().to_owned(), import.ty()))
            .collect();
        for (module_name, name, ty) in imports {
            let ExternType::Func(ty) = ty else {
                return Err(format!("the oracle imports {name}, which is not a function"));
            };
            let hook = name.clone();
            linker
                .func_new(&module_name, &name, ty, move |caller, params, results| {
                    host_call(&hook, caller, params, results)
                })
                .map_err(|e| e.to_string())?;
        }
        Ok(Oracle {
            engine,
            module,
            linker,
        })
    }

    /// Reads one file as go-taglib does; `Ok(None)` when TagLib cannot open it, `Err` on a trap.
    pub(crate) fn read(
        &self,
        file: Box<dyn ReadSeek>,
        length: u64,
        name: &str,
    ) -> Result<Option<TaglibRead>, String> {
        self.read_inner(file, length, name).map_err(|e| e.to_string())
    }

    fn read_inner(
        &self,
        file: Box<dyn ReadSeek>,
        length: u64,
        name: &str,
    ) -> wasmtime::Result<Option<TaglibRead>> {
        let mut store = Store::new(&self.engine, Host { file, length });
        let instance = self.linker.instantiate(&mut store, &self.module)?;
        instance
            .get_typed_func::<(), ()>(&mut store, "_initialize")?
            .call(&mut store, ())?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| wasmtime::Error::msg("the oracle has no memory"))?;
        let mut name_bytes = name.as_bytes().to_vec();
        name_bytes.push(0);
        let name_ptr = instance
            .get_typed_func::<u32, u32>(&mut store, "malloc")?
            .call(&mut store, u32::try_from(name_bytes.len())?)?;
        memory.write(&mut store, name_ptr as usize, &name_bytes)?;
        let opened = instance
            .get_typed_func::<(u32, u32, u32), u32>(&mut store, "taglib_stream_open")?
            .call(&mut store, (1, name_ptr, 0))?;
        if opened == 0 {
            return Ok(None);
        }
        let (handle, format) = {
            let data = memory.data(&store);
            (read_u32(data, opened)?, read_u8(data, opened + 4)?)
        };
        let mut call = |export: &str| -> wasmtime::Result<u32> {
            instance
                .get_typed_func::<u32, u32>(&mut store, export)?
                .call(&mut store, handle)
        };
        let tags_ptr = call("taglib_handle_tags")?;
        let raw_ptr = call("taglib_handle_raw_tags")?;
        let props_ptr = call("taglib_handle_properties")?;
        let read = collect(&memory, &store, format, tags_ptr, raw_ptr, props_ptr)?;
        instance
            .get_typed_func::<u32, ()>(&mut store, "taglib_file_close")?
            .call(&mut store, handle)?;
        Ok(Some(read))
    }
}

fn collect(
    memory: &Memory,
    store: &Store<Host>,
    format: u8,
    tags_ptr: u32,
    raw_ptr: u32,
    props_ptr: u32,
) -> wasmtime::Result<TaglibRead> {
    let data = memory.data(store);
    let mut read = TaglibRead {
        format: TaglibFormat::from_number(format),
        ..TaglibRead::default()
    };
    TaglibRead::push_rows(&mut read.tags, read_rows(data, tags_ptr)?);
    TaglibRead::push_rows(&mut read.raw, read_rows(data, raw_ptr)?);
    if props_ptr != 0 {
        let images = read_rows(data, read_u32(data, props_ptr + 20)?)?
            .iter()
            .filter(|row| row.splitn(3, '\t').count() == 3)
            .count();
        read.properties = TaglibProperties {
            length_ms: read_u32(data, props_ptr)?,
            channels: read_u32(data, props_ptr + 4)?,
            sample_rate: read_u32(data, props_ptr + 8)?,
            bitrate: read_u32(data, props_ptr + 12)?,
            bits_per_sample: read_u32(data, props_ptr + 16)?,
            images,
            codec: read_cstr(data, read_u32(data, props_ptr + 24)?)?,
        };
    }
    Ok(read)
}

fn host_call(
    name: &str,
    mut caller: Caller<'_, Host>,
    params: &[Val],
    results: &mut [Val],
) -> wasmtime::Result<()> {
    match name {
        "stream_read" => {
            let ptr = arg_i32(params, 1) as u32 as usize;
            let len = (arg_i32(params, 2) as u32 as usize).min(MAX_BLOCK);
            let mut block = vec![0u8; len];
            let mut filled = 0;
            while filled < len {
                match caller.data_mut().file.read(&mut block[filled..]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            let memory = memory_of(&mut caller)?;
            memory.write(&mut caller, ptr, &block[..filled])?;
            results[0] = Val::I32(i32::try_from(filled)?);
        }
        "stream_seek" => {
            let offset = arg_i64(params, 1);
            let target = match arg_i32(params, 2) {
                0 => u64::try_from(offset).ok().map(SeekFrom::Start),
                1 => Some(SeekFrom::Current(offset)),
                2 => Some(SeekFrom::End(offset)),
                _ => None,
            };
            let moved = target.is_some_and(|to| caller.data_mut().file.seek(to).is_ok());
            results[0] = Val::I32(if moved { 0 } else { 1 });
        }
        "stream_length" => {
            results[0] = Val::I64(i64::try_from(caller.data().length)?);
        }
        "random_get" => {
            let ptr = arg_i32(params, 0) as u32 as usize;
            let len = arg_i32(params, 1) as u32 as usize;
            let memory = memory_of(&mut caller)?;
            memory.write(&mut caller, ptr, &vec![0u8; len])?;
            results[0] = Val::I32(0);
        }
        "__cxa_allocate_exception" | "__cxa_throw" | "proc_exit" => {
            return Err(wasmtime::Error::msg(format!("the oracle called {name}")));
        }
        _ => {
            for result in results.iter_mut() {
                *result = Val::I32(EBADF);
            }
        }
    }
    Ok(())
}

fn memory_of(caller: &mut Caller<'_, Host>) -> wasmtime::Result<Memory> {
    caller
        .get_export("memory")
        .and_then(Extern::into_memory)
        .ok_or_else(|| wasmtime::Error::msg("the oracle has no memory"))
}

fn arg_i32(params: &[Val], at: usize) -> i32 {
    params.get(at).and_then(Val::i32).unwrap_or(0)
}

fn arg_i64(params: &[Val], at: usize) -> i64 {
    params.get(at).and_then(Val::i64).unwrap_or(0)
}

fn read_u8(data: &[u8], ptr: u32) -> wasmtime::Result<u8> {
    data.get(ptr as usize)
        .copied()
        .ok_or_else(|| wasmtime::Error::msg("a pointer past the oracle's memory"))
}

fn read_u32(data: &[u8], ptr: u32) -> wasmtime::Result<u32> {
    let at = ptr as usize;
    let bytes = data
        .get(at..at + 4)
        .ok_or_else(|| wasmtime::Error::msg("a pointer past the oracle's memory"))?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// A C string; empty for a null pointer.
fn read_cstr(data: &[u8], ptr: u32) -> wasmtime::Result<String> {
    if ptr == 0 {
        return Ok(String::new());
    }
    let tail = data
        .get(ptr as usize..)
        .ok_or_else(|| wasmtime::Error::msg("a pointer past the oracle's memory"))?;
    let end = tail
        .iter()
        .position(|b| *b == 0)
        .ok_or_else(|| wasmtime::Error::msg("an unterminated string in the oracle's memory"))?;
    Ok(String::from_utf8_lossy(&tail[..end]).into_owned())
}

/// A null-terminated array of C strings; empty for a null pointer.
fn read_rows(data: &[u8], ptr: u32) -> wasmtime::Result<Vec<String>> {
    let mut rows = Vec::new();
    if ptr == 0 {
        return Ok(rows);
    }
    let mut at = ptr;
    loop {
        let row = read_u32(data, at)?;
        if row == 0 {
            return Ok(rows);
        }
        rows.push(read_cstr(data, row)?);
        at += 4;
    }
}
