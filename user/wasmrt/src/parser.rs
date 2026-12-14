//! Zero-allocation WebAssembly 1.0 binary parser.
//!
//! Parses a `.wasm` byte slice into fixed-capacity tables inside `Module`
//! (stored in `.bss`). Never panics on malformed input: any invalid magic,
//! truncated section, bad LEB128, or capacity overflow returns `Err(TRAP_PARSE)`.

use crate::syscall::TRAP_PARSE;

pub const MAX_TYPES: usize = 64;
pub const MAX_PARAMS: usize = 16;
pub const MAX_RESULTS: usize = 4;
pub const MAX_IMPORTS: usize = 32;
pub const MAX_FUNCS: usize = 256;
pub const MAX_GLOBALS: usize = 64;
pub const MAX_EXPORTS: usize = 64;
pub const MAX_TABLE: usize = 256;
pub const MAX_DATA_SEGS: usize = 64;
pub const MAX_ELEM_SEGS: usize = 32;
pub const MAX_LOCAL_DECLS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ValType {
    I32 = 0,
    I64 = 1,
    F32 = 2,
    F64 = 3,
}

impl ValType {
    pub fn from_byte(b: u8) -> Result<Self, i64> {
        match b {
            0x7f => Ok(Self::I32),
            0x7e => Ok(Self::I64),
            0x7d => Ok(Self::F32),
            0x7c => Ok(Self::F64),
            _ => Err(TRAP_PARSE),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FuncType {
    pub params: [ValType; MAX_PARAMS],
    pub param_len: u8,
    pub results: [ValType; MAX_RESULTS],
    pub result_len: u8,
}

impl FuncType {
    pub const EMPTY: Self = Self {
        params: [ValType::I32; MAX_PARAMS],
        param_len: 0,
        results: [ValType::I32; MAX_RESULTS],
        result_len: 0,
    };

    pub fn matches(&self, other: &Self) -> bool {
        if self.param_len != other.param_len || self.result_len != other.result_len {
            return false;
        }
        for i in 0..self.param_len as usize {
            if self.params[i] != other.params[i] {
                return false;
            }
        }
        for i in 0..self.result_len as usize {
            if self.results[i] != other.results[i] {
                return false;
            }
        }
        true
    }
}

/// Host imports recognized in the `"basekernel"` import module.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HostFn {
    Write,
    Read,
    Exit,
    YieldNow,
    GetPid,
    Sleep,
    Uptime,
    Spawn,
    Wait,
    ReadDir,
    Open,
    Close,
    Pwrite,
    Create,
    Mkdir,
    Unlink,
    Truncate,
}

#[derive(Clone, Copy)]
pub struct ImportFunc {
    pub type_idx: u32,
    pub host: HostFn,
}

#[derive(Clone, Copy)]
pub struct GlobalDef {
    pub mutable: bool,
    pub init: u64,
}

#[derive(Clone, Copy)]
pub struct ExportDef {
    pub name_start: u32,
    pub name_len: u32,
    pub kind: u8,
    pub index: u32,
}

#[derive(Clone, Copy)]
pub struct CodeBody {
    pub local_count: u32,
    pub body_start: u32,
    pub body_end: u32,
}

#[derive(Clone, Copy)]
pub struct DataSeg {
    pub offset: u32,
    pub data_start: u32,
    pub data_len: u32,
}

#[derive(Clone, Copy)]
pub struct ElemSeg {
    pub offset: u32,
    pub func_indices_start: u32,
    pub count: u32,
}

/// Parsed representation of a `.wasm` binary (lives in `.bss`).
pub struct Module {
    pub types: [FuncType; MAX_TYPES],
    pub type_count: usize,

    pub imports: [ImportFunc; MAX_IMPORTS],
    pub import_count: usize,

    /// Type index for each defined (non-imported) function.
    pub func_types: [u32; MAX_FUNCS],
    pub func_count: usize,

    /// Code body for each defined function (indexed parallel to `func_types`).
    pub bodies: [CodeBody; MAX_FUNCS],
    pub body_count: usize,

    pub has_memory: bool,
    pub mem_min: u32,
    pub mem_max: Option<u32>,

    pub table_min: u32,

    pub globals: [GlobalDef; MAX_GLOBALS],
    pub global_count: usize,

    pub exports: [ExportDef; MAX_EXPORTS],
    pub export_count: usize,

    pub start_func: Option<u32>,

    pub data_segs: [DataSeg; MAX_DATA_SEGS],
    pub data_seg_count: usize,

    pub elem_segs: [ElemSeg; MAX_ELEM_SEGS],
    pub elem_seg_count: usize,
    pub elem_funcs: [u32; MAX_TABLE],
    pub elem_func_count: usize,
}

impl Module {
    pub const fn empty() -> Self {
        Self {
            types: [FuncType::EMPTY; MAX_TYPES],
            type_count: 0,
            imports: [ImportFunc {
                type_idx: 0,
                host: HostFn::Write,
            }; MAX_IMPORTS],
            import_count: 0,
            func_types: [0; MAX_FUNCS],
            func_count: 0,
            bodies: [CodeBody {
                local_count: 0,
                body_start: 0,
                body_end: 0,
            }; MAX_FUNCS],
            body_count: 0,
            has_memory: false,
            mem_min: 0,
            mem_max: None,
            table_min: 0,
            globals: [GlobalDef {
                mutable: false,
                init: 0,
            }; MAX_GLOBALS],
            global_count: 0,
            exports: [ExportDef {
                name_start: 0,
                name_len: 0,
                kind: 0,
                index: 0,
            }; MAX_EXPORTS],
            export_count: 0,
            start_func: None,
            data_segs: [DataSeg {
                offset: 0,
                data_start: 0,
                data_len: 0,
            }; MAX_DATA_SEGS],
            data_seg_count: 0,
            elem_segs: [ElemSeg {
                offset: 0,
                func_indices_start: 0,
                count: 0,
            }; MAX_ELEM_SEGS],
            elem_seg_count: 0,
            elem_funcs: [0; MAX_TABLE],
            elem_func_count: 0,
        }
    }

    /// Returns the `FuncType` of function `func_idx` (imports first, then local).
    pub fn func_type(&self, func_idx: u32) -> Result<&FuncType, i64> {
        let idx = func_idx as usize;
        let type_idx = if idx < self.import_count {
            self.imports[idx].type_idx as usize
        } else {
            let local = idx - self.import_count;
            if local >= self.func_count {
                return Err(TRAP_PARSE);
            }
            self.func_types[local] as usize
        };
        if type_idx >= self.type_count {
            return Err(TRAP_PARSE);
        }
        Ok(&self.types[type_idx])
    }

    /// Finds an exported function by name (e.g. `"_start"`).
    pub fn find_export_func(&self, wasm: &[u8], name: &[u8]) -> Option<u32> {
        for i in 0..self.export_count {
            let e = self.exports[i];
            if e.kind == 0 {
                let s = e.name_start as usize;
                let end = s + e.name_len as usize;
                if end <= wasm.len() && &wasm[s..end] == name {
                    return Some(e.index);
                }
            }
        }
        None
    }

    /// Parses `wasm` into `self`.
    pub fn parse(&mut self, wasm: &[u8]) -> Result<(), i64> {
        let mut r = Reader::new(wasm);
        if r.read_bytes(4)? != b"\0asm" || r.read_bytes(4)? != [1, 0, 0, 0] {
            return Err(TRAP_PARSE);
        }

        while !r.eof() {
            let sec_id = r.read_u8()?;
            let sec_len = r.read_u32()? as usize;
            let sec_end = r.pos.checked_add(sec_len).ok_or(TRAP_PARSE)?;
            if sec_end > wasm.len() {
                return Err(TRAP_PARSE);
            }
            let mut sr = Reader::slice(wasm, r.pos, sec_end);
            match sec_id {
                0 => {} // Custom section: ignore
                1 => self.parse_type_section(&mut sr)?,
                2 => self.parse_import_section(&mut sr)?,
                3 => self.parse_function_section(&mut sr)?,
                4 => self.parse_table_section(&mut sr)?,
                5 => self.parse_memory_section(&mut sr)?,
                6 => self.parse_global_section(&mut sr)?,
                7 => self.parse_export_section(&mut sr)?,
                8 => {
                    self.start_func = Some(sr.read_u32()?);
                }
                9 => self.parse_element_section(&mut sr)?,
                10 => self.parse_code_section(&mut sr)?,
                11 => self.parse_data_section(&mut sr)?,
                _ => return Err(TRAP_PARSE),
            }
            if sec_id != 0 && !sr.eof() {
                return Err(TRAP_PARSE);
            }
            r.pos = sec_end;
        }

        if self.func_count != self.body_count {
            return Err(TRAP_PARSE);
        }
        Ok(())
    }

    fn parse_type_section(&mut self, r: &mut Reader<'_>) -> Result<(), i64> {
        let count = r.read_u32()? as usize;
        if count > MAX_TYPES - self.type_count {
            return Err(TRAP_PARSE);
        }
        for _ in 0..count {
            if r.read_u8()? != 0x60 {
                return Err(TRAP_PARSE);
            }
            let mut ft = FuncType::EMPTY;
            let pcount = r.read_u32()? as usize;
            if pcount > MAX_PARAMS {
                return Err(TRAP_PARSE);
            }
            ft.param_len = pcount as u8;
            for i in 0..pcount {
                ft.params[i] = ValType::from_byte(r.read_u8()?)?;
            }
            let rcount = r.read_u32()? as usize;
            if rcount > MAX_RESULTS {
                return Err(TRAP_PARSE);
            }
            ft.result_len = rcount as u8;
            for i in 0..rcount {
                ft.results[i] = ValType::from_byte(r.read_u8()?)?;
            }
            self.types[self.type_count] = ft;
            self.type_count += 1;
        }
        Ok(())
    }

    fn parse_import_section(&mut self, r: &mut Reader<'_>) -> Result<(), i64> {
        let count = r.read_u32()? as usize;
        if count > MAX_IMPORTS - self.import_count {
            return Err(TRAP_PARSE);
        }
        for _ in 0..count {
            let mod_len = r.read_u32()? as usize;
            let mod_name = r.read_bytes(mod_len)?;
            let fn_len = r.read_u32()? as usize;
            let fn_name = r.read_bytes(fn_len)?;
            let kind = r.read_u8()?;
            if kind != 0x00 {
                // Only function imports are supported in M7a.
                return Err(TRAP_PARSE);
            }
            let type_idx = r.read_u32()?;
            if type_idx as usize >= self.type_count {
                return Err(TRAP_PARSE);
            }
            if mod_name != b"basekernel" {
                return Err(TRAP_PARSE);
            }
            let host = match fn_name {
                b"write" => HostFn::Write,
                b"read" => HostFn::Read,
                b"exit" => HostFn::Exit,
                b"yield_now" => HostFn::YieldNow,
                b"getpid" => HostFn::GetPid,
                b"sleep" => HostFn::Sleep,
                b"uptime" => HostFn::Uptime,
                b"spawn" => HostFn::Spawn,
                b"wait" => HostFn::Wait,
                b"readdir" => HostFn::ReadDir,
                b"open" => HostFn::Open,
                b"close" => HostFn::Close,
                b"pwrite" => HostFn::Pwrite,
                b"create" => HostFn::Create,
                b"mkdir" => HostFn::Mkdir,
                b"unlink" => HostFn::Unlink,
                b"truncate" => HostFn::Truncate,
                _ => return Err(TRAP_PARSE),
            };
            self.imports[self.import_count] = ImportFunc { type_idx, host };
            self.import_count += 1;
        }
        Ok(())
    }

    fn parse_function_section(&mut self, r: &mut Reader<'_>) -> Result<(), i64> {
        let count = r.read_u32()? as usize;
        if count > MAX_FUNCS - self.func_count {
            return Err(TRAP_PARSE);
        }
        for _ in 0..count {
            let type_idx = r.read_u32()?;
            if type_idx as usize >= self.type_count {
                return Err(TRAP_PARSE);
            }
            self.func_types[self.func_count] = type_idx;
            self.func_count += 1;
        }
        Ok(())
    }

    fn parse_table_section(&mut self, r: &mut Reader<'_>) -> Result<(), i64> {
        let count = r.read_u32()? as usize;
        if count > 1 {
            return Err(TRAP_PARSE);
        }
        for _ in 0..count {
            let elem_type = r.read_u8()?;
            if elem_type != 0x70 {
                // Only funcref tables.
                return Err(TRAP_PARSE);
            }
            let (min, _max) = read_limits(r)?;
            if min as usize > MAX_TABLE {
                return Err(TRAP_PARSE);
            }
            self.table_min = min;
        }
        Ok(())
    }

    fn parse_memory_section(&mut self, r: &mut Reader<'_>) -> Result<(), i64> {
        let count = r.read_u32()? as usize;
        if count > 1 {
            return Err(TRAP_PARSE);
        }
        if count == 1 {
            let (min, max) = read_limits(r)?;
            self.has_memory = true;
            self.mem_min = min;
            self.mem_max = max;
        }
        Ok(())
    }

    fn parse_global_section(&mut self, r: &mut Reader<'_>) -> Result<(), i64> {
        let count = r.read_u32()? as usize;
        if count > MAX_GLOBALS - self.global_count {
            return Err(TRAP_PARSE);
        }
        for _ in 0..count {
            let _ty = ValType::from_byte(r.read_u8()?)?;
            let mut_flag = r.read_u8()?;
            if mut_flag > 1 {
                return Err(TRAP_PARSE);
            }
            let init = read_const_expr(r)?;
            self.globals[self.global_count] = GlobalDef {
                mutable: mut_flag == 1,
                init,
            };
            self.global_count += 1;
        }
        Ok(())
    }

    fn parse_export_section(&mut self, r: &mut Reader<'_>) -> Result<(), i64> {
        let count = r.read_u32()? as usize;
        if count > MAX_EXPORTS - self.export_count {
            return Err(TRAP_PARSE);
        }
        for _ in 0..count {
            let name_len = r.read_u32()? as usize;
            let name_start = r.pos;
            let _ = r.read_bytes(name_len)?;
            let kind = r.read_u8()?;
            let index = r.read_u32()?;
            self.exports[self.export_count] = ExportDef {
                name_start: name_start as u32,
                name_len: name_len as u32,
                kind,
                index,
            };
            self.export_count += 1;
        }
        Ok(())
    }

    fn parse_element_section(&mut self, r: &mut Reader<'_>) -> Result<(), i64> {
        let count = r.read_u32()? as usize;
        if count > MAX_ELEM_SEGS - self.elem_seg_count {
            return Err(TRAP_PARSE);
        }
        for _ in 0..count {
            let flags = r.read_u32()?;
            if flags != 0 {
                // Only active table-0 segments.
                return Err(TRAP_PARSE);
            }
            let offset = read_const_expr(r)? as u32;
            let fn_count = r.read_u32()? as usize;
            let start = self.elem_func_count;
            if start + fn_count > MAX_TABLE {
                return Err(TRAP_PARSE);
            }
            for _ in 0..fn_count {
                self.elem_funcs[self.elem_func_count] = r.read_u32()?;
                self.elem_func_count += 1;
            }
            self.elem_segs[self.elem_seg_count] = ElemSeg {
                offset,
                func_indices_start: start as u32,
                count: fn_count as u32,
            };
            self.elem_seg_count += 1;
        }
        Ok(())
    }

    fn parse_code_section(&mut self, r: &mut Reader<'_>) -> Result<(), i64> {
        let count = r.read_u32()? as usize;
        if count > MAX_FUNCS - self.body_count {
            return Err(TRAP_PARSE);
        }
        for _ in 0..count {
            let body_size = r.read_u32()? as usize;
            let body_end = r.pos.checked_add(body_size).ok_or(TRAP_PARSE)?;
            if body_end > r.end {
                return Err(TRAP_PARSE);
            }
            let mut br = Reader::slice(r.bytes, r.pos, body_end);
            let local_decl_groups = br.read_u32()? as usize;
            if local_decl_groups > MAX_LOCAL_DECLS {
                return Err(TRAP_PARSE);
            }
            let mut total_locals: u32 = 0;
            for _ in 0..local_decl_groups {
                let n = br.read_u32()?;
                let _ty = ValType::from_byte(br.read_u8()?)?;
                total_locals = total_locals.checked_add(n).ok_or(TRAP_PARSE)?;
            }
            if total_locals > 1024 {
                return Err(TRAP_PARSE);
            }
            self.bodies[self.body_count] = CodeBody {
                local_count: total_locals,
                body_start: br.pos as u32,
                body_end: body_end as u32,
            };
            self.body_count += 1;
            r.pos = body_end;
        }
        Ok(())
    }

    fn parse_data_section(&mut self, r: &mut Reader<'_>) -> Result<(), i64> {
        let count = r.read_u32()? as usize;
        if count > MAX_DATA_SEGS - self.data_seg_count {
            return Err(TRAP_PARSE);
        }
        for _ in 0..count {
            let flags = r.read_u32()?;
            if flags != 0 {
                // Active memory-0 data segments.
                return Err(TRAP_PARSE);
            }
            let offset = read_const_expr(r)? as u32;
            let data_len = r.read_u32()? as usize;
            let data_start = r.pos;
            let _ = r.read_bytes(data_len)?;
            self.data_segs[self.data_seg_count] = DataSeg {
                offset,
                data_start: data_start as u32,
                data_len: data_len as u32,
            };
            self.data_seg_count += 1;
        }
        Ok(())
    }
}

fn read_limits(r: &mut Reader<'_>) -> Result<(u32, Option<u32>), i64> {
    match r.read_u8()? {
        0x00 => Ok((r.read_u32()?, None)),
        0x01 => {
            let min = r.read_u32()?;
            let max = r.read_u32()?;
            if min > max {
                return Err(TRAP_PARSE);
            }
            Ok((min, Some(max)))
        }
        _ => Err(TRAP_PARSE),
    }
}

fn read_const_expr(r: &mut Reader<'_>) -> Result<u64, i64> {
    let op = r.read_u8()?;
    let val = match op {
        0x41 => r.read_i32()? as u32 as u64,
        0x42 => r.read_i64()? as u64,
        _ => return Err(TRAP_PARSE),
    };
    if r.read_u8()? != 0x0b {
        return Err(TRAP_PARSE);
    }
    Ok(val)
}

/// Bounds-checked cursor over a byte slice with LEB128 decoders.
pub struct Reader<'a> {
    pub bytes: &'a [u8],
    pub pos: usize,
    pub end: usize,
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            end: bytes.len(),
        }
    }

    pub fn slice(bytes: &'a [u8], start: usize, end: usize) -> Self {
        Self {
            bytes,
            pos: start,
            end,
        }
    }

    pub fn eof(&self) -> bool {
        self.pos >= self.end
    }

    pub fn read_u8(&mut self) -> Result<u8, i64> {
        if self.pos >= self.end {
            return Err(TRAP_PARSE);
        }
        let b = self.bytes[self.pos];
        self.pos += 1;
        Ok(b)
    }

    pub fn read_bytes(&mut self, n: usize) -> Result<&'a [u8], i64> {
        let next = self.pos.checked_add(n).ok_or(TRAP_PARSE)?;
        if next > self.end {
            return Err(TRAP_PARSE);
        }
        let out = &self.bytes[self.pos..next];
        self.pos = next;
        Ok(out)
    }

    pub fn read_u32(&mut self) -> Result<u32, i64> {
        let mut result: u32 = 0;
        let mut shift: u32 = 0;
        for _ in 0..5 {
            let byte = self.read_u8()?;
            result |= ((byte & 0x7f) as u32) << shift;
            if byte & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(TRAP_PARSE)
    }

    pub fn read_i32(&mut self) -> Result<i32, i64> {
        let mut result: i32 = 0;
        let mut shift: u32 = 0;
        for _ in 0..5 {
            let byte = self.read_u8()?;
            result |= ((byte & 0x7f) as i32).wrapping_shl(shift);
            shift += 7;
            if byte & 0x80 == 0 {
                if shift < 32 && (byte & 0x40) != 0 {
                    result |= !0i32 << shift;
                }
                return Ok(result);
            }
        }
        Err(TRAP_PARSE)
    }

    pub fn read_i64(&mut self) -> Result<i64, i64> {
        let mut result: i64 = 0;
        let mut shift: u32 = 0;
        for _ in 0..10 {
            let byte = self.read_u8()?;
            result |= ((byte & 0x7f) as i64).wrapping_shl(shift);
            shift += 7;
            if byte & 0x80 == 0 {
                if shift < 64 && (byte & 0x40) != 0 {
                    result |= !0i64 << shift;
                }
                return Ok(result);
            }
        }
        Err(TRAP_PARSE)
    }
}
