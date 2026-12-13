//! Zero-JIT WebAssembly 1.0 stack-machine interpreter running in EL0.
//!
//! Security properties:
//! - Structured control flow and a separate call/value stack (in `.bss`, never
//!   inside WASM linear memory): linear-memory overflows cannot corrupt return
//!   addresses or interpreter state.
//! - Typed `call_indirect` validates table bounds and exact function signature.
//! - Every linear-memory load/store and host-import buffer checks 64-bit
//!   effective addresses `(base as u64) + (offset as u64) + width <= mem_bytes`,
//!   preventing 32-bit wraparound bypasses. Above mapped linear memory sits an
//!   unmapped EL0 hardware guard region as a second layer of defense.

use crate::parser::{HostFn, MAX_GLOBALS, MAX_TABLE, Module, Reader};
use crate::syscall::{
    self, TRAP_CALL_INDIRECT, TRAP_DIV_ZERO, TRAP_OOB, TRAP_PARSE, TRAP_STACK_OVERFLOW,
    TRAP_UNREACHABLE, TRAP_UNSUPPORTED, USER_WASM_MEM_BASE, WASM_PAGE_SIZE,
};

const MAX_VALUE_STACK: usize = 4096;
const MAX_LOCALS_POOL: usize = 4096;
const MAX_CALL_DEPTH: usize = 256;
const MAX_LABELS: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LabelKind {
    Function,
    Block,
    Loop,
    If,
}

#[derive(Clone, Copy)]
struct Label {
    kind: LabelKind,
    start_pc: usize,
    end_pc: usize,
    stack_base: usize,
    param_arity: usize,
    result_arity: usize,
}

impl Label {
    const EMPTY: Self = Self {
        kind: LabelKind::Function,
        start_pc: 0,
        end_pc: 0,
        stack_base: 0,
        param_arity: 0,
        result_arity: 0,
    };
}

#[derive(Clone, Copy)]
struct CallFrame {
    func_idx: u32,
    return_pc: usize,
    body_end: usize,
    locals_base: usize,
    locals_len: usize,
    label_base: usize,
    stack_base: usize,
    result_arity: usize,
}

impl CallFrame {
    const EMPTY: Self = Self {
        func_idx: 0,
        return_pc: 0,
        body_end: 0,
        locals_base: 0,
        locals_len: 0,
        label_base: 0,
        stack_base: 0,
        result_arity: 0,
    };
}

/// Execution state for one WASM instance (stored in `.bss`).
pub struct Vm {
    stack: [u64; MAX_VALUE_STACK],
    sp: usize,

    locals: [u64; MAX_LOCALS_POOL],
    lp: usize,

    frames: [CallFrame; MAX_CALL_DEPTH],
    fp: usize,

    labels: [Label; MAX_LABELS],
    lbl_p: usize,

    globals: [u64; MAX_GLOBALS],
    table: [u32; MAX_TABLE],
    table_len: usize,

    mem_pages: usize,
}

impl Vm {
    pub const fn empty() -> Self {
        Self {
            stack: [0; MAX_VALUE_STACK],
            sp: 0,
            locals: [0; MAX_LOCALS_POOL],
            lp: 0,
            frames: [CallFrame::EMPTY; MAX_CALL_DEPTH],
            fp: 0,
            labels: [Label::EMPTY; MAX_LABELS],
            lbl_p: 0,
            globals: [0; MAX_GLOBALS],
            // Stores `func_idx + 1`, with 0 meaning uninitialized, so VM stays
            // all-zero in `.bss` instead of inflating `.data`.
            table: [0; MAX_TABLE],
            table_len: 0,
            mem_pages: 0,
        }
    }

    /// Instantiates `module`: allocates linear memory through `SYS_MEM_GROW`,
    /// loads data/element segments, initializes globals, and runs the optional
    /// start function.
    pub fn instantiate(&mut self, module: &Module, wasm: &[u8]) -> Result<(), i64> {
        // Globals
        for i in 0..module.global_count {
            self.globals[i] = module.globals[i].init;
        }

        // Linear memory
        if module.has_memory && module.mem_min > 0 {
            let old = syscall::mem_grow(module.mem_min as usize);
            if old < 0 {
                return Err(TRAP_OOB);
            }
            self.mem_pages = module.mem_min as usize;
        }

        // Active data segments
        for i in 0..module.data_seg_count {
            let seg = module.data_segs[i];
            let dst_addr = self.check_mem_range(seg.offset, seg.data_len)?;
            let src_start = seg.data_start as usize;
            let src_end = src_start + seg.data_len as usize;
            if src_end > wasm.len() {
                return Err(TRAP_PARSE);
            }
            // SAFETY: `check_mem_range` verified `[dst_addr, dst_addr + len)`
            // lies inside mapped writable linear memory at USER_WASM_MEM_BASE.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    wasm.as_ptr().add(src_start),
                    dst_addr as *mut u8,
                    seg.data_len as usize,
                );
            }
        }

        // Function table & active element segments
        self.table_len = module.table_min as usize;
        for i in 0..module.elem_seg_count {
            let seg = module.elem_segs[i];
            let off = seg.offset as usize;
            let cnt = seg.count as usize;
            if off.checked_add(cnt).is_none_or(|e| e > self.table_len) {
                return Err(TRAP_OOB);
            }
            let src = seg.func_indices_start as usize;
            for j in 0..cnt {
                self.table[off + j] = module.elem_funcs[src + j] + 1;
            }
        }

        if let Some(start_idx) = module.start_func {
            self.call_export(module, wasm, start_idx)?;
        }
        Ok(())
    }

    /// Calls `func_idx` (e.g. `"_start"`) and returns its `i32` result (or 0
    /// if the function has no return value).
    pub fn call_export(&mut self, module: &Module, wasm: &[u8], func_idx: u32) -> Result<i64, i64> {
        let ft = *module.func_type(func_idx)?;
        if ft.param_len != 0 {
            return Err(TRAP_PARSE);
        }
        self.enter_func(module, func_idx, 0)?;
        self.run(module, wasm)?;
        if ft.result_len == 0 {
            Ok(0)
        } else {
            Ok(self.pop_i32()? as i64)
        }
    }

    #[inline]
    fn mem_bytes(&self) -> u64 {
        (self.mem_pages as u64) * (WASM_PAGE_SIZE as u64)
    }

    /// Checks `[offset, offset + len)` against current linear memory size and
    /// returns the corresponding EL0 virtual address.
    #[inline]
    fn check_mem_range(&self, offset: u32, len: u32) -> Result<usize, i64> {
        let start = offset as u64;
        let end = start + (len as u64);
        if end > self.mem_bytes() {
            return Err(TRAP_OOB);
        }
        Ok(USER_WASM_MEM_BASE + (start as usize))
    }

    #[inline]
    fn mem_ea(&self, base: u32, offset: u32, width: u64) -> Result<usize, i64> {
        let ea = (base as u64) + (offset as u64);
        let end = ea + width;
        if end > self.mem_bytes() {
            return Err(TRAP_OOB);
        }
        Ok(USER_WASM_MEM_BASE + (ea as usize))
    }

    #[inline]
    fn push(&mut self, v: u64) -> Result<(), i64> {
        if self.sp >= MAX_VALUE_STACK {
            return Err(TRAP_STACK_OVERFLOW);
        }
        self.stack[self.sp] = v;
        self.sp += 1;
        Ok(())
    }

    #[inline]
    fn pop(&mut self) -> Result<u64, i64> {
        if self.sp == 0 {
            return Err(TRAP_PARSE);
        }
        self.sp -= 1;
        Ok(self.stack[self.sp])
    }

    #[inline]
    fn pop_i32(&mut self) -> Result<i32, i64> {
        Ok(self.pop()? as u32 as i32)
    }

    #[inline]
    fn pop_u32(&mut self) -> Result<u32, i64> {
        Ok(self.pop()? as u32)
    }

    #[inline]
    fn pop_i64(&mut self) -> Result<i64, i64> {
        Ok(self.pop()? as i64)
    }

    fn push_label(&mut self, label: Label) -> Result<(), i64> {
        if self.lbl_p >= MAX_LABELS {
            return Err(TRAP_STACK_OVERFLOW);
        }
        self.labels[self.lbl_p] = label;
        self.lbl_p += 1;
        Ok(())
    }

    /// Pushes a `CallFrame` for a local WASM function (or executes a host
    /// import immediately). Returns `Ok(Some(new_pc))` for a local function or
    /// `Ok(None)` if a host import ran inline.
    fn enter_func(
        &mut self,
        module: &Module,
        func_idx: u32,
        return_pc: usize,
    ) -> Result<Option<usize>, i64> {
        let idx = func_idx as usize;
        if idx < module.import_count {
            self.call_host(module.imports[idx].host)?;
            return Ok(None);
        }
        let local_idx = idx - module.import_count;
        if local_idx >= module.func_count {
            return Err(TRAP_PARSE);
        }
        if self.fp >= MAX_CALL_DEPTH {
            return Err(TRAP_STACK_OVERFLOW);
        }
        let ft = module.types[module.func_types[local_idx] as usize];
        let body = module.bodies[local_idx];
        let param_n = ft.param_len as usize;
        let total_locals = param_n + body.local_count as usize;

        if self.sp < param_n || self.lp + total_locals > MAX_LOCALS_POOL {
            return Err(TRAP_STACK_OVERFLOW);
        }

        let locals_base = self.lp;
        // Pop arguments in reverse into locals[0..param_n].
        for i in (0..param_n).rev() {
            self.locals[locals_base + i] = self.pop()?;
        }
        // Zero-initialize declared non-parameter locals.
        for i in param_n..total_locals {
            self.locals[locals_base + i] = 0;
        }
        self.lp += total_locals;

        let stack_base = self.sp;
        let label_base = self.lbl_p;
        self.frames[self.fp] = CallFrame {
            func_idx,
            return_pc,
            body_end: body.body_end as usize,
            locals_base,
            locals_len: total_locals,
            label_base,
            stack_base,
            result_arity: ft.result_len as usize,
        };
        self.fp += 1;

        self.push_label(Label {
            kind: LabelKind::Function,
            start_pc: body.body_start as usize,
            end_pc: body.body_end as usize,
            stack_base,
            param_arity: 0,
            result_arity: ft.result_len as usize,
        })?;

        Ok(Some(body.body_start as usize))
    }

    /// Executes a `"basekernel"` host import, checking linear-memory buffers
    /// before forwarding to EL1 via `svc #0`.
    fn call_host(&mut self, host: HostFn) -> Result<(), i64> {
        match host {
            HostFn::Write => {
                let len = self.pop_u32()?;
                let ptr = self.pop_u32()?;
                let handle = self.pop_u32()?;
                let addr = self.check_mem_range(ptr, len)?;
                let ret = syscall::write(handle as u64, addr, len as usize);
                self.push(ret as u32 as u64)?;
            }
            HostFn::Read => {
                let len = self.pop_u32()?;
                let ptr = self.pop_u32()?;
                let offset = self.pop_u32()?;
                let handle = self.pop_u32()?;
                let addr = self.check_mem_range(ptr, len)?;
                let ret = syscall::read(handle as u64, offset as usize, addr, len as usize);
                self.push(ret as u32 as u64)?;
            }
            HostFn::Exit => {
                let code = self.pop_i32()?;
                syscall::exit(code as i64);
            }
            HostFn::YieldNow => {
                let ret = syscall::yield_now();
                self.push(ret as u32 as u64)?;
            }
            HostFn::GetPid => {
                let ret = syscall::getpid();
                self.push(ret as u32 as u64)?;
            }
            HostFn::Sleep => {
                let ticks = self.pop_u32()?;
                let ret = syscall::sleep(ticks as u64);
                self.push(ret as u32 as u64)?;
            }
            HostFn::Uptime => {
                let ret = syscall::uptime();
                self.push(ret as u64)?;
            }
            HostFn::Spawn => {
                let cap_count = self.pop_u32()?;
                let specs_ptr = self.pop_u32()?;
                let file_handle = self.pop_u32()?;
                let byte_len = cap_count.checked_mul(12).ok_or(TRAP_OOB)?;
                let addr = self.check_mem_range(specs_ptr, byte_len)?;
                let ret = syscall::spawn(file_handle as u64, addr, cap_count as usize);
                self.push(ret as u32 as u64)?;
            }
            HostFn::Wait => {
                let proc_handle = self.pop_u32()?;
                let ret = syscall::wait(proc_handle as u64);
                self.push(ret as u32 as u64)?;
            }
            HostFn::ReadDir => {
                let len = self.pop_u32()?;
                let ptr = self.pop_u32()?;
                let index = self.pop_u32()?;
                let handle = self.pop_u32()?;
                let addr = self.check_mem_range(ptr, len)?;
                let ret = syscall::readdir(handle as u64, index as u64, addr, len as usize);
                self.push(ret as u32 as u64)?;
            }
            HostFn::Open => {
                let rights = self.pop_u32()?;
                let name_len = self.pop_u32()?;
                let name_ptr = self.pop_u32()?;
                let handle = self.pop_u32()?;
                let addr = self.check_mem_range(name_ptr, name_len)?;
                let ret = syscall::open(handle as u64, addr, name_len as usize, rights as u64);
                self.push(ret as u32 as u64)?;
            }
            HostFn::Close => {
                let handle = self.pop_u32()?;
                let ret = syscall::close(handle as u64);
                self.push(ret as u32 as u64)?;
            }
            HostFn::Pwrite => {
                let len = self.pop_u32()?;
                let ptr = self.pop_u32()?;
                let offset = self.pop_u32()?;
                let handle = self.pop_u32()?;
                let addr = self.check_mem_range(ptr, len)?;
                let ret = syscall::pwrite(handle as u64, offset as usize, addr, len as usize);
                self.push(ret as u32 as u64)?;
            }
            HostFn::Create => {
                let rights = self.pop_u32()?;
                let name_len = self.pop_u32()?;
                let name_ptr = self.pop_u32()?;
                let handle = self.pop_u32()?;
                let addr = self.check_mem_range(name_ptr, name_len)?;
                let ret = syscall::create(handle as u64, addr, name_len as usize, rights as u64);
                self.push(ret as u32 as u64)?;
            }
            HostFn::Mkdir => {
                let name_len = self.pop_u32()?;
                let name_ptr = self.pop_u32()?;
                let handle = self.pop_u32()?;
                let addr = self.check_mem_range(name_ptr, name_len)?;
                let ret = syscall::mkdir(handle as u64, addr, name_len as usize);
                self.push(ret as u32 as u64)?;
            }
            HostFn::Unlink => {
                let name_len = self.pop_u32()?;
                let name_ptr = self.pop_u32()?;
                let handle = self.pop_u32()?;
                let addr = self.check_mem_range(name_ptr, name_len)?;
                let ret = syscall::unlink(handle as u64, addr, name_len as usize);
                self.push(ret as u32 as u64)?;
            }
            HostFn::Truncate => {
                let new_size = self.pop_u32()?;
                let handle = self.pop_u32()?;
                let ret = syscall::truncate(handle as u64, new_size as u64);
                self.push(ret as u32 as u64)?;
            }
        }
        Ok(())
    }

    /// Unwinds the current function frame and returns its caller's `return_pc`,
    /// or `None` if the top-level call finished.
    fn return_from_func(&mut self) -> Result<Option<usize>, i64> {
        let frame = self.frames[self.fp - 1];
        let arity = frame.result_arity;
        if self.sp < frame.stack_base + arity {
            return Err(TRAP_PARSE);
        }
        let src = self.sp - arity;
        for i in 0..arity {
            self.stack[frame.stack_base + i] = self.stack[src + i];
        }
        self.sp = frame.stack_base + arity;
        self.lbl_p = frame.label_base;
        self.lp = frame.locals_base;
        self.fp -= 1;
        if self.fp == 0 {
            Ok(None)
        } else {
            Ok(Some(frame.return_pc))
        }
    }

    /// Executes a WASM `br depth` relative to the current function's label stack.
    fn branch(&mut self, depth: u32, wasm: &[u8]) -> Result<Option<usize>, i64> {
        let frame = self.frames[self.fp - 1];
        let avail = self.lbl_p - frame.label_base;
        let d = depth as usize;
        if d >= avail {
            return Err(TRAP_PARSE);
        }
        let target_idx = self.lbl_p - 1 - d;
        let mut label = self.labels[target_idx];

        let keep = if label.kind == LabelKind::Loop {
            label.param_arity
        } else {
            label.result_arity
        };
        if self.sp < label.stack_base + keep {
            return Err(TRAP_PARSE);
        }
        let src = self.sp - keep;
        for i in 0..keep {
            self.stack[label.stack_base + i] = self.stack[src + i];
        }
        self.sp = label.stack_base + keep;

        match label.kind {
            LabelKind::Loop => {
                // Keep the Loop label on the stack and jump back to its body.
                self.lbl_p = target_idx + 1;
                Ok(Some(label.start_pc))
            }
            LabelKind::Function => self.return_from_func(),
            LabelKind::Block | LabelKind::If => {
                if label.end_pc == 0 {
                    label.end_pc = find_matching_end(wasm, label.start_pc, frame.body_end)?;
                }
                self.lbl_p = target_idx;
                Ok(Some(label.end_pc))
            }
        }
    }

    /// Main interpreter dispatch loop.
    fn run(&mut self, module: &Module, wasm: &[u8]) -> Result<(), i64> {
        let mut pc = self.labels[0].start_pc;

        loop {
            let frame = self.frames[self.fp - 1];
            let mut r = Reader::slice(wasm, pc, frame.body_end);
            let op = r.read_u8()?;

            match op {
                // --- Control -------------------------------------------------
                0x00 => return Err(TRAP_UNREACHABLE), // unreachable
                0x01 => {}                            // nop
                0x02 | 0x03 => {
                    // block / loop
                    let (param_arity, result_arity) = read_block_type(&mut r, module)?;
                    let start_pc = r.pos;
                    if self.sp < param_arity {
                        return Err(TRAP_PARSE);
                    }
                    self.push_label(Label {
                        kind: if op == 0x02 {
                            LabelKind::Block
                        } else {
                            LabelKind::Loop
                        },
                        start_pc,
                        end_pc: 0,
                        stack_base: self.sp - param_arity,
                        param_arity,
                        result_arity,
                    })?;
                }
                0x04 => {
                    // if
                    let (param_arity, result_arity) = read_block_type(&mut r, module)?;
                    let cond = self.pop_i32()?;
                    let start_pc = r.pos;
                    if self.sp < param_arity {
                        return Err(TRAP_PARSE);
                    }
                    if cond != 0 {
                        self.push_label(Label {
                            kind: LabelKind::If,
                            start_pc,
                            end_pc: 0,
                            stack_base: self.sp - param_arity,
                            param_arity,
                            result_arity,
                        })?;
                    } else {
                        match find_matching_else_or_end(wasm, start_pc, frame.body_end)? {
                            ElseOrEnd::Else(else_pc) => {
                                self.push_label(Label {
                                    kind: LabelKind::If,
                                    start_pc: else_pc,
                                    end_pc: 0,
                                    stack_base: self.sp - param_arity,
                                    param_arity,
                                    result_arity,
                                })?;
                                r.pos = else_pc;
                            }
                            ElseOrEnd::End(end_pc) => {
                                r.pos = end_pc;
                            }
                        }
                    }
                }
                0x05 => {
                    // else (reached at the end of a taken `then` branch)
                    let label = self.labels[self.lbl_p - 1];
                    self.lbl_p -= 1;
                    let end_pc = find_matching_end(wasm, r.pos, frame.body_end)?;
                    // Keep `result_arity` values at `label.stack_base`.
                    let keep = label.result_arity;
                    let src = self.sp - keep;
                    for i in 0..keep {
                        self.stack[label.stack_base + i] = self.stack[src + i];
                    }
                    self.sp = label.stack_base + keep;
                    r.pos = end_pc;
                }
                0x0b => {
                    // end
                    let label = self.labels[self.lbl_p - 1];
                    self.lbl_p -= 1;
                    if label.kind == LabelKind::Function {
                        match self.return_from_func()? {
                            Some(ret_pc) => {
                                pc = ret_pc;
                                continue;
                            }
                            None => return Ok(()),
                        }
                    }
                }
                0x0c => {
                    // br
                    let depth = r.read_u32()?;
                    match self.branch(depth, wasm)? {
                        Some(next_pc) => {
                            pc = next_pc;
                            continue;
                        }
                        None => return Ok(()),
                    }
                }
                0x0d => {
                    // br_if
                    let depth = r.read_u32()?;
                    if self.pop_i32()? != 0 {
                        match self.branch(depth, wasm)? {
                            Some(next_pc) => {
                                pc = next_pc;
                                continue;
                            }
                            None => return Ok(()),
                        }
                    }
                }
                0x0e => {
                    // br_table
                    let count = r.read_u32()? as usize;
                    let idx = self.pop_u32()? as usize;
                    let mut chosen = None;
                    for i in 0..count {
                        let d = r.read_u32()?;
                        if i == idx {
                            chosen = Some(d);
                        }
                    }
                    let default_d = r.read_u32()?;
                    let depth = chosen.unwrap_or(default_d);
                    match self.branch(depth, wasm)? {
                        Some(next_pc) => {
                            pc = next_pc;
                            continue;
                        }
                        None => return Ok(()),
                    }
                }
                0x0f => {
                    // return
                    match self.return_from_func()? {
                        Some(ret_pc) => {
                            pc = ret_pc;
                            continue;
                        }
                        None => return Ok(()),
                    }
                }
                0x10 => {
                    // call
                    let func_idx = r.read_u32()?;
                    let ret_pc = r.pos;
                    if let Some(new_pc) = self.enter_func(module, func_idx, ret_pc)? {
                        pc = new_pc;
                        continue;
                    }
                }
                0x11 => {
                    // call_indirect
                    let type_idx = r.read_u32()? as usize;
                    let table_idx = r.read_u32()?;
                    if table_idx != 0 || type_idx >= module.type_count {
                        return Err(TRAP_CALL_INDIRECT);
                    }
                    let elem_idx = self.pop_u32()? as usize;
                    if elem_idx >= self.table_len {
                        return Err(TRAP_CALL_INDIRECT);
                    }
                    let raw_idx = self.table[elem_idx];
                    if raw_idx == 0 {
                        return Err(TRAP_CALL_INDIRECT);
                    }
                    let func_idx = raw_idx - 1;
                    let expected = &module.types[type_idx];
                    let actual = module.func_type(func_idx)?;
                    if !expected.matches(actual) {
                        return Err(TRAP_CALL_INDIRECT);
                    }
                    let ret_pc = r.pos;
                    if let Some(new_pc) = self.enter_func(module, func_idx, ret_pc)? {
                        pc = new_pc;
                        continue;
                    }
                }

                // --- Parametric ----------------------------------------------
                0x1a => {
                    let _ = self.pop()?;
                }
                0x1b => {
                    let c = self.pop_i32()?;
                    let v2 = self.pop()?;
                    let v1 = self.pop()?;
                    self.push(if c != 0 { v1 } else { v2 })?;
                }

                // --- Variables -----------------------------------------------
                0x20 => {
                    let idx = r.read_u32()? as usize;
                    if idx >= frame.locals_len {
                        return Err(TRAP_PARSE);
                    }
                    let v = self.locals[frame.locals_base + idx];
                    self.push(v)?;
                }
                0x21 => {
                    let idx = r.read_u32()? as usize;
                    if idx >= frame.locals_len {
                        return Err(TRAP_PARSE);
                    }
                    self.locals[frame.locals_base + idx] = self.pop()?;
                }
                0x22 => {
                    let idx = r.read_u32()? as usize;
                    if idx >= frame.locals_len || self.sp == 0 {
                        return Err(TRAP_PARSE);
                    }
                    self.locals[frame.locals_base + idx] = self.stack[self.sp - 1];
                }
                0x23 => {
                    let idx = r.read_u32()? as usize;
                    if idx >= module.global_count {
                        return Err(TRAP_PARSE);
                    }
                    self.push(self.globals[idx])?;
                }
                0x24 => {
                    let idx = r.read_u32()? as usize;
                    if idx >= module.global_count || !module.globals[idx].mutable {
                        return Err(TRAP_PARSE);
                    }
                    self.globals[idx] = self.pop()?;
                }

                // --- Memory loads --------------------------------------------
                0x28..=0x35 => {
                    let _align = r.read_u32()?;
                    let offset = r.read_u32()?;
                    let base = self.pop_u32()?;
                    let val: u64 = match op {
                        0x28 => {
                            let a = self.mem_ea(base, offset, 4)?;
                            // SAFETY: `mem_ea` bounds-checked 4 bytes in mapped linear memory.
                            unsafe { (a as *const u32).read_unaligned() as u64 }
                        }
                        0x29 => {
                            let a = self.mem_ea(base, offset, 8)?;
                            // SAFETY: `mem_ea` bounds-checked 8 bytes in mapped linear memory.
                            unsafe { (a as *const u64).read_unaligned() }
                        }
                        0x2c => {
                            let a = self.mem_ea(base, offset, 1)?;
                            // SAFETY: `mem_ea` bounds-checked 1 byte in mapped linear memory.
                            unsafe { (*(a as *const i8) as i32) as u32 as u64 }
                        }
                        0x2d => {
                            let a = self.mem_ea(base, offset, 1)?;
                            // SAFETY: `mem_ea` bounds-checked 1 byte in mapped linear memory.
                            unsafe { *(a as *const u8) as u64 }
                        }
                        0x2e => {
                            let a = self.mem_ea(base, offset, 2)?;
                            // SAFETY: `mem_ea` bounds-checked 2 bytes in mapped linear memory.
                            unsafe { ((a as *const i16).read_unaligned() as i32) as u32 as u64 }
                        }
                        0x2f => {
                            let a = self.mem_ea(base, offset, 2)?;
                            // SAFETY: `mem_ea` bounds-checked 2 bytes in mapped linear memory.
                            unsafe { (a as *const u16).read_unaligned() as u64 }
                        }
                        0x30 => {
                            let a = self.mem_ea(base, offset, 1)?;
                            // SAFETY: `mem_ea` bounds-checked 1 byte in mapped linear memory.
                            unsafe { (*(a as *const i8) as i64) as u64 }
                        }
                        0x31 => {
                            let a = self.mem_ea(base, offset, 1)?;
                            // SAFETY: `mem_ea` bounds-checked 1 byte in mapped linear memory.
                            unsafe { *(a as *const u8) as u64 }
                        }
                        0x32 => {
                            let a = self.mem_ea(base, offset, 2)?;
                            // SAFETY: `mem_ea` bounds-checked 2 bytes in mapped linear memory.
                            unsafe { ((a as *const i16).read_unaligned() as i64) as u64 }
                        }
                        0x33 => {
                            let a = self.mem_ea(base, offset, 2)?;
                            // SAFETY: `mem_ea` bounds-checked 2 bytes in mapped linear memory.
                            unsafe { (a as *const u16).read_unaligned() as u64 }
                        }
                        0x34 => {
                            let a = self.mem_ea(base, offset, 4)?;
                            // SAFETY: `mem_ea` bounds-checked 4 bytes in mapped linear memory.
                            unsafe { ((a as *const i32).read_unaligned() as i64) as u64 }
                        }
                        0x35 => {
                            let a = self.mem_ea(base, offset, 4)?;
                            // SAFETY: `mem_ea` bounds-checked 4 bytes in mapped linear memory.
                            unsafe { (a as *const u32).read_unaligned() as u64 }
                        }
                        _ => return Err(TRAP_UNSUPPORTED),
                    };
                    self.push(val)?;
                }

                // --- Memory stores -------------------------------------------
                0x36..=0x3e => {
                    let _align = r.read_u32()?;
                    let offset = r.read_u32()?;
                    let val = self.pop()?;
                    let base = self.pop_u32()?;
                    match op {
                        0x36 => {
                            let a = self.mem_ea(base, offset, 4)?;
                            // SAFETY: `mem_ea` bounds-checked 4 bytes in mapped linear memory.
                            unsafe { (a as *mut u32).write_unaligned(val as u32) };
                        }
                        0x37 => {
                            let a = self.mem_ea(base, offset, 8)?;
                            // SAFETY: `mem_ea` bounds-checked 8 bytes in mapped linear memory.
                            unsafe { (a as *mut u64).write_unaligned(val) };
                        }
                        0x3a | 0x3c => {
                            let a = self.mem_ea(base, offset, 1)?;
                            // SAFETY: `mem_ea` bounds-checked 1 byte in mapped linear memory.
                            unsafe { *(a as *mut u8) = val as u8 };
                        }
                        0x3b | 0x3d => {
                            let a = self.mem_ea(base, offset, 2)?;
                            // SAFETY: `mem_ea` bounds-checked 2 bytes in mapped linear memory.
                            unsafe { (a as *mut u16).write_unaligned(val as u16) };
                        }
                        0x3e => {
                            let a = self.mem_ea(base, offset, 4)?;
                            // SAFETY: `mem_ea` bounds-checked 4 bytes in mapped linear memory.
                            unsafe { (a as *mut u32).write_unaligned(val as u32) };
                        }
                        _ => return Err(TRAP_UNSUPPORTED),
                    }
                }
                0x3f => {
                    // memory.size
                    let _mem_idx = r.read_u8()?;
                    self.push(self.mem_pages as u64)?;
                }
                0x40 => {
                    // memory.grow
                    let _mem_idx = r.read_u8()?;
                    let delta = self.pop_u32()? as usize;
                    let within_max = module.mem_max.is_none_or(|m| {
                        self.mem_pages.checked_add(delta).is_some_and(|n| n <= m as usize)
                    });
                    if !within_max {
                        self.push(u32::MAX as u64)?;
                    } else {
                        let old = syscall::mem_grow(delta);
                        if old < 0 {
                            self.push(u32::MAX as u64)?;
                        } else {
                            self.mem_pages += delta;
                            self.push(old as u32 as u64)?;
                        }
                    }
                }

                // --- Constants -----------------------------------------------
                0x41 => {
                    let v = r.read_i32()?;
                    self.push(v as u32 as u64)?;
                }
                0x42 => {
                    let v = r.read_i64()?;
                    self.push(v as u64)?;
                }

                // --- i32 comparisons -----------------------------------------
                0x45 => {
                    let a = self.pop_u32()?;
                    self.push((a == 0) as u64)?;
                }
                0x46..=0x4f => {
                    let b = self.pop_u32()?;
                    let a = self.pop_u32()?;
                    let res = match op {
                        0x46 => a == b,
                        0x47 => a != b,
                        0x48 => (a as i32) < (b as i32),
                        0x49 => a < b,
                        0x4a => (a as i32) > (b as i32),
                        0x4b => a > b,
                        0x4c => (a as i32) <= (b as i32),
                        0x4d => a <= b,
                        0x4e => (a as i32) >= (b as i32),
                        0x4f => a >= b,
                        _ => unreachable!(),
                    };
                    self.push(res as u64)?;
                }

                // --- i64 comparisons -----------------------------------------
                0x50 => {
                    let a = self.pop()?;
                    self.push((a == 0) as u64)?;
                }
                0x51..=0x5a => {
                    let b = self.pop()?;
                    let a = self.pop()?;
                    let res = match op {
                        0x51 => a == b,
                        0x52 => a != b,
                        0x53 => (a as i64) < (b as i64),
                        0x54 => a < b,
                        0x55 => (a as i64) > (b as i64),
                        0x56 => a > b,
                        0x57 => (a as i64) <= (b as i64),
                        0x58 => a <= b,
                        0x59 => (a as i64) >= (b as i64),
                        0x5a => a >= b,
                        _ => unreachable!(),
                    };
                    self.push(res as u64)?;
                }

                // --- i32 numeric ---------------------------------------------
                0x67 => {
                    let a = self.pop_u32()?;
                    self.push(a.leading_zeros() as u64)?;
                }
                0x68 => {
                    let a = self.pop_u32()?;
                    self.push(a.trailing_zeros() as u64)?;
                }
                0x69 => {
                    let a = self.pop_u32()?;
                    self.push(a.count_ones() as u64)?;
                }
                0x6a..=0x78 => {
                    let b = self.pop_u32()?;
                    let a = self.pop_u32()?;
                    let res: u32 = match op {
                        0x6a => a.wrapping_add(b),
                        0x6b => a.wrapping_sub(b),
                        0x6c => a.wrapping_mul(b),
                        0x6d => {
                            let (ai, bi) = (a as i32, b as i32);
                            if bi == 0 || (ai == i32::MIN && bi == -1) {
                                return Err(TRAP_DIV_ZERO);
                            }
                            ai.wrapping_div(bi) as u32
                        }
                        0x6e => {
                            if b == 0 {
                                return Err(TRAP_DIV_ZERO);
                            }
                            a / b
                        }
                        0x6f => {
                            let (ai, bi) = (a as i32, b as i32);
                            if bi == 0 {
                                return Err(TRAP_DIV_ZERO);
                            }
                            if ai == i32::MIN && bi == -1 {
                                0
                            } else {
                                ai.wrapping_rem(bi) as u32
                            }
                        }
                        0x70 => {
                            if b == 0 {
                                return Err(TRAP_DIV_ZERO);
                            }
                            a % b
                        }
                        0x71 => a & b,
                        0x72 => a | b,
                        0x73 => a ^ b,
                        0x74 => a.wrapping_shl(b),
                        0x75 => (a as i32).wrapping_shr(b) as u32,
                        0x76 => a.wrapping_shr(b),
                        0x77 => a.rotate_left(b),
                        0x78 => a.rotate_right(b),
                        _ => unreachable!(),
                    };
                    self.push(res as u64)?;
                }

                // --- i64 numeric ---------------------------------------------
                0x79 => {
                    let a = self.pop()?;
                    self.push(a.leading_zeros() as u64)?;
                }
                0x7a => {
                    let a = self.pop()?;
                    self.push(a.trailing_zeros() as u64)?;
                }
                0x7b => {
                    let a = self.pop()?;
                    self.push(a.count_ones() as u64)?;
                }
                0x7c..=0x8a => {
                    let b = self.pop()?;
                    let a = self.pop()?;
                    let res: u64 = match op {
                        0x7c => a.wrapping_add(b),
                        0x7d => a.wrapping_sub(b),
                        0x7e => a.wrapping_mul(b),
                        0x7f => {
                            let (ai, bi) = (a as i64, b as i64);
                            if bi == 0 || (ai == i64::MIN && bi == -1) {
                                return Err(TRAP_DIV_ZERO);
                            }
                            ai.wrapping_div(bi) as u64
                        }
                        0x80 => {
                            if b == 0 {
                                return Err(TRAP_DIV_ZERO);
                            }
                            a / b
                        }
                        0x81 => {
                            let (ai, bi) = (a as i64, b as i64);
                            if bi == 0 {
                                return Err(TRAP_DIV_ZERO);
                            }
                            if ai == i64::MIN && bi == -1 {
                                0
                            } else {
                                ai.wrapping_rem(bi) as u64
                            }
                        }
                        0x82 => {
                            if b == 0 {
                                return Err(TRAP_DIV_ZERO);
                            }
                            a % b
                        }
                        0x83 => a & b,
                        0x84 => a | b,
                        0x85 => a ^ b,
                        0x86 => a.wrapping_shl(b as u32),
                        0x87 => (a as i64).wrapping_shr(b as u32) as u64,
                        0x88 => a.wrapping_shr(b as u32),
                        0x89 => a.rotate_left(b as u32),
                        0x8a => a.rotate_right(b as u32),
                        _ => unreachable!(),
                    };
                    self.push(res)?;
                }

                // --- Conversions & sign extension ----------------------------
                0xa7 => {
                    let a = self.pop()?;
                    self.push((a as u32) as u64)?;
                }
                0xac => {
                    let a = self.pop_i32()?;
                    self.push((a as i64) as u64)?;
                }
                0xad => {
                    let a = self.pop_u32()?;
                    self.push(a as u64)?;
                }
                0xc0 => {
                    let a = self.pop_i32()?;
                    self.push(((a as i8) as i32) as u32 as u64)?;
                }
                0xc1 => {
                    let a = self.pop_i32()?;
                    self.push(((a as i16) as i32) as u32 as u64)?;
                }
                0xc2 => {
                    let a = self.pop_i64()?;
                    self.push(((a as i8) as i64) as u64)?;
                }
                0xc3 => {
                    let a = self.pop_i64()?;
                    self.push(((a as i16) as i64) as u64)?;
                }
                0xc4 => {
                    let a = self.pop_i64()?;
                    self.push(((a as i32) as i64) as u64)?;
                }

                // --- Bulk memory (0xfc prefix) -------------------------------
                0xfc => {
                    let sub = r.read_u32()?;
                    match sub {
                        10 => {
                            // memory.copy
                            let _dst_mem = r.read_u8()?;
                            let _src_mem = r.read_u8()?;
                            let n = self.pop_u32()?;
                            let s = self.pop_u32()?;
                            let d = self.pop_u32()?;
                            let src_addr = self.check_mem_range(s, n)?;
                            let dst_addr = self.check_mem_range(d, n)?;
                            // SAFETY: both ranges are bounds-checked inside linear memory;
                            // `ptr::copy` handles overlapping regions per spec.
                            unsafe {
                                core::ptr::copy(
                                    src_addr as *const u8,
                                    dst_addr as *mut u8,
                                    n as usize,
                                );
                            }
                        }
                        11 => {
                            // memory.fill
                            let _dst_mem = r.read_u8()?;
                            let n = self.pop_u32()?;
                            let val = self.pop_u32()? as u8;
                            let d = self.pop_u32()?;
                            let dst_addr = self.check_mem_range(d, n)?;
                            // SAFETY: range is bounds-checked inside linear memory.
                            unsafe {
                                core::ptr::write_bytes(dst_addr as *mut u8, val, n as usize);
                            }
                        }
                        _ => return Err(TRAP_UNSUPPORTED),
                    }
                }

                _ => return Err(TRAP_UNSUPPORTED),
            }

            pc = r.pos;
        }
    }
}

fn read_block_type(r: &mut Reader<'_>, module: &Module) -> Result<(usize, usize), i64> {
    let first = r.read_u8()?;
    match first {
        0x40 => Ok((0, 0)),
        0x7f | 0x7e | 0x7d | 0x7c => Ok((0, 1)),
        _ => {
            // Rewind 1 byte and decode signed 33-bit type index.
            r.pos -= 1;
            let idx = r.read_i32()?;
            if idx < 0 || (idx as usize) >= module.type_count {
                return Err(TRAP_PARSE);
            }
            let ft = &module.types[idx as usize];
            Ok((ft.param_len as usize, ft.result_len as usize))
        }
    }
}

enum ElseOrEnd {
    Else(usize),
    End(usize),
}

/// Scans forward from `start_pc` (right after a `block`/`loop`/`if`/`else`
/// header) to the byte right after its matching `end` (`0x0b`).
fn find_matching_end(wasm: &[u8], start_pc: usize, body_end: usize) -> Result<usize, i64> {
    let mut r = Reader::slice(wasm, start_pc, body_end);
    let mut depth: usize = 0;
    while !r.eof() {
        let op = r.read_u8()?;
        match op {
            0x02 | 0x03 | 0x04 => {
                skip_block_type(&mut r)?;
                depth += 1;
            }
            0x0b => {
                if depth == 0 {
                    return Ok(r.pos);
                }
                depth -= 1;
            }
            _ => skip_immediates(op, &mut r)?,
        }
    }
    Err(TRAP_PARSE)
}

/// Scans forward from right after an `if` header for the matching `else` or
/// `end` at nesting depth 0.
fn find_matching_else_or_end(
    wasm: &[u8],
    start_pc: usize,
    body_end: usize,
) -> Result<ElseOrEnd, i64> {
    let mut r = Reader::slice(wasm, start_pc, body_end);
    let mut depth: usize = 0;
    while !r.eof() {
        let op = r.read_u8()?;
        match op {
            0x02 | 0x03 | 0x04 => {
                skip_block_type(&mut r)?;
                depth += 1;
            }
            0x05 if depth == 0 => return Ok(ElseOrEnd::Else(r.pos)),
            0x0b => {
                if depth == 0 {
                    return Ok(ElseOrEnd::End(r.pos));
                }
                depth -= 1;
            }
            _ => skip_immediates(op, &mut r)?,
        }
    }
    Err(TRAP_PARSE)
}

fn skip_block_type(r: &mut Reader<'_>) -> Result<(), i64> {
    let b = r.read_u8()?;
    if matches!(b, 0x40 | 0x7f | 0x7e | 0x7d | 0x7c) {
        return Ok(());
    }
    r.pos -= 1;
    let _ = r.read_i32()?;
    Ok(())
}

fn skip_immediates(op: u8, r: &mut Reader<'_>) -> Result<(), i64> {
    match op {
        0x0c | 0x0d | 0x10 | 0x20..=0x24 => {
            let _ = r.read_u32()?;
        }
        0x0e => {
            let n = r.read_u32()? as usize;
            for _ in 0..=n {
                let _ = r.read_u32()?;
            }
        }
        0x11 => {
            let _ = r.read_u32()?;
            let _ = r.read_u32()?;
        }
        0x28..=0x3e => {
            let _ = r.read_u32()?;
            let _ = r.read_u32()?;
        }
        0x3f | 0x40 => {
            let _ = r.read_u8()?;
        }
        0x41 => {
            let _ = r.read_i32()?;
        }
        0x42 => {
            let _ = r.read_i64()?;
        }
        0x43 => {
            let _ = r.read_bytes(4)?;
        }
        0x44 => {
            let _ = r.read_bytes(8)?;
        }
        0xfc => {
            let sub = r.read_u32()?;
            match sub {
                10 => {
                    let _ = r.read_bytes(2)?;
                }
                11 => {
                    let _ = r.read_u8()?;
                }
                _ => return Err(TRAP_UNSUPPORTED),
            }
        }
        _ => {}
    }
    Ok(())
}
