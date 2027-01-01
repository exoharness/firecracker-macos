// Copyright 2026 The firecracker-macos authors.
// SPDX-License-Identifier: Apache-2.0

//! vCPUs.

use std::collections::BTreeMap;
use std::ffi::c_int;
use std::mem::offset_of;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use kvm_bindings::*;

use crate::hv::*;
use crate::memory::Fault;
use crate::vm::VmShared;
use crate::{Result, err};

const MPIDR_EL1: u16 = 0xc005;
const ID_AA64PFR1_EL1: u16 = 0xc021;
const ID_AA64DFR0_EL1: u16 = 0xc028;
const SCTLR_EL1: u16 = 0xc080;
const CNTV_CTL_EL0: u16 = 0xdf19;
const CNTV_CVAL_EL0: u16 = 0xdf1a;

/// The system registers that make up the state of a vCPU, apart from the timer. The framework
/// uses the same numbers for them as KVM.
const SYS_REGS: &[u16] = &[
    MPIDR_EL1,
    0xc000, // MIDR_EL1
    0xc020, // ID_AA64PFR0_EL1
    ID_AA64PFR1_EL1,
    ID_AA64DFR0_EL1,
    0xc029, // ID_AA64DFR1_EL1
    0xc030, // ID_AA64ISAR0_EL1
    0xc031, // ID_AA64ISAR1_EL1
    0xc038, // ID_AA64MMFR0_EL1
    0xc039, // ID_AA64MMFR1_EL1
    0xc03a, // ID_AA64MMFR2_EL1
    0x8010, // MDCCINT_EL1
    0x8012, // MDSCR_EL1
    SCTLR_EL1,
    0xc081, // ACTLR_EL1
    0xc082, // CPACR_EL1
    0xc100, // TTBR0_EL1
    0xc101, // TTBR1_EL1
    0xc102, // TCR_EL1
    0xc108, // APIAKEYLO_EL1
    0xc109, // APIAKEYHI_EL1
    0xc10a, // APIBKEYLO_EL1
    0xc10b, // APIBKEYHI_EL1
    0xc110, // APDAKEYLO_EL1
    0xc111, // APDAKEYHI_EL1
    0xc112, // APDBKEYLO_EL1
    0xc113, // APDBKEYHI_EL1
    0xc118, // APGAKEYLO_EL1
    0xc119, // APGAKEYHI_EL1
    0xc288, // AFSR0_EL1
    0xc289, // AFSR1_EL1
    0xc290, // ESR_EL1
    0xc300, // FAR_EL1
    0xc3a0, // PAR_EL1
    0xc510, // MAIR_EL1
    0xc518, // AMAIR_EL1
    0xc600, // VBAR_EL1
    0xc681, // CONTEXTIDR_EL1
    0xc684, // TPIDR_EL1
    0xc687, // SCXTNUM_EL1
    0xc708, // CNTKCTL_EL1
    0xd000, // CSSELR_EL1
    0xde82, // TPIDR_EL0
    0xde83, // TPIDRRO_EL0
    0xde87, // SCXTNUM_EL0
];

/// The hardware breakpoint registers: DBGBVR, DBGBCR, DBGWVR and DBGWCR, 16 of each at most.
fn debug_regs() -> impl Iterator<Item = u16> {
    (0..16).flat_map(|n| (4..8).map(move |op2| 0x8000 | n << 3 | op2))
}

/// The registers of the interrupt controller that belong to a vCPU, all of which can only be
/// read by the thread of the vCPU.
const REDISTRIBUTOR_REGS: [u32; 18] = [
    0x10080, 0x10100, 0x10180, 0x10200, 0x10280, 0x10300, 0x10380, 0x10400, 0x10404, 0x10408,
    0x1040c, 0x10410, 0x10414, 0x10418, 0x1041c, 0x10c00, 0x10c04, 0x10008,
];
const ICC_CTLR_EL1: u16 = 0xc664;
const ICC_SRE_EL1: u16 = 0xc665;
const ICC_REGS: [u16; 9] = [
    ICC_SRE_EL1,
    ICC_CTLR_EL1,
    0xc666, // ICC_IGRPEN0_EL1
    0xc667, // ICC_IGRPEN1_EL1
    0xc230, // ICC_PMR_EL1
    0xc643, // ICC_BPR0_EL1
    0xc663, // ICC_BPR1_EL1
    0xc644, // ICC_AP0R0_EL1
    0xc648, // ICC_AP1R0_EL1
];

const PSTATE_EL1H_MASKED: u64 = 0x3c5;
/// The bits of SCTLR_EL1 that are one while the MMU and the caches are off.
const SCTLR_RESET: u64 = 0x30d0_0800;

const fn sys_reg_id(reg: u16) -> u64 {
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM64_SYSREG as u64 | reg as u64
}

const fn core_reg_id(size: u64, offset: usize) -> u64 {
    KVM_REG_ARM64 | size | KVM_REG_ARM_CORE as u64 | (offset / size_of::<u32>()) as u64
}

// KVM has the numbers of the counter and the compare value the wrong way around, and keeps them
// that way for compatibility.
const TIMER_CTL: u64 = sys_reg_id(CNTV_CTL_EL0);
const TIMER_CNT: u64 = sys_reg_id(CNTV_CVAL_EL0);
const TIMER_CVAL: u64 = sys_reg_id(0xdf02);

/// Where the framework keeps a register that KVM has an ID for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reg {
    General(u32),
    Status(u32),
    Vector(u32),
    System(u16),
    Counter,
    /// Exists with KVM, but only for 32-bit guests.
    Zero,
}

fn locate(id: u64) -> Option<Reg> {
    match id {
        TIMER_CTL => return Some(Reg::System(CNTV_CTL_EL0)),
        TIMER_CVAL => return Some(Reg::System(CNTV_CVAL_EL0)),
        TIMER_CNT => return Some(Reg::Counter),
        _ => (),
    }
    let number = id & 0xffff;
    match (id >> KVM_REG_ARM_COPROC_SHIFT) as u32 & 0xfff {
        0x10 => (),
        0x13 => return Some(Reg::System(number as u16)),
        _ => return None,
    }
    let offset = number as usize * size_of::<u32>();
    const REGS: usize = offset_of!(kvm_regs, regs);
    const SP: usize = REGS + offset_of!(user_pt_regs, sp);
    const PC: usize = REGS + offset_of!(user_pt_regs, pc);
    const PSTATE: usize = REGS + offset_of!(user_pt_regs, pstate);
    const SP_EL1: usize = offset_of!(kvm_regs, sp_el1);
    const ELR_EL1: usize = offset_of!(kvm_regs, elr_el1);
    const SPSR: usize = offset_of!(kvm_regs, spsr);
    const SPSR_END: usize = SPSR + 5 * 8;
    const VREGS: usize = offset_of!(kvm_regs, fp_regs) + offset_of!(user_fpsimd_state, vregs);
    const VREGS_END: usize = VREGS + 32 * 16;
    const FPSR: usize = offset_of!(kvm_regs, fp_regs) + offset_of!(user_fpsimd_state, fpsr);
    const FPCR: usize = offset_of!(kvm_regs, fp_regs) + offset_of!(user_fpsimd_state, fpcr);
    Some(match offset {
        SP => Reg::System(0xc208),
        PC => Reg::General(HV_REG_PC),
        PSTATE => Reg::General(HV_REG_CPSR),
        SP_EL1 => Reg::System(0xe208),
        ELR_EL1 => Reg::System(0xc201),
        SPSR => Reg::System(0xc200),
        FPSR => Reg::Status(HV_REG_FPSR),
        FPCR => Reg::Status(HV_REG_FPCR),
        _ if offset < SP => Reg::General(HV_REG_X0 + (offset / 8) as u32),
        _ if (SPSR..SPSR_END).contains(&offset) => Reg::Zero,
        _ if (VREGS..VREGS_END).contains(&offset) => Reg::Vector(((offset - VREGS) / 16) as u32),
        _ => return None,
    })
}

/// The core registers, in KVM's order.
fn core_reg_ids() -> impl Iterator<Item = u64> {
    let regs = offset_of!(kvm_regs, regs);
    let vectors = offset_of!(kvm_regs, fp_regs);
    // X0 to X30, SP, PC, PSTATE, SP_EL1, ELR_EL1 and five SPSRs.
    (0..41)
        .map(move |n| core_reg_id(KVM_REG_SIZE_U64, regs + n * 8))
        .chain((0..32).map(move |n| core_reg_id(KVM_REG_SIZE_U128, vectors + n * 16)))
        .chain((0..2).map(move |n| core_reg_id(KVM_REG_SIZE_U32, vectors + 512 + n * 4)))
}

fn reg_size(id: u64) -> usize {
    1 << ((id & KVM_REG_SIZE_MASK) >> KVM_REG_SIZE_SHIFT)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Power {
    Off,
    /// Another vCPU asked for it to start here, with this argument.
    Starting {
        entry: u64,
        argument: u64,
    },
    On,
}

/// The interrupt controller registers of a vCPU: what to write once it exists, and later what
/// its thread read last.
#[derive(Debug, Default)]
struct GicRegs {
    redistributor: Vec<(u32, u32)>,
    icc: Vec<(u16, u64)>,
}

/// What other threads can reach of a vCPU.
#[derive(Debug)]
pub struct VcpuShared {
    mpidr: u64,
    /// The framework's ID, or `NOT_CREATED`.
    hv_id: AtomicU64,
    /// The registers set before the vCPU exists.
    waiting: Mutex<BTreeMap<u64, u128>>,
    gic: Mutex<GicRegs>,
    power: Mutex<Power>,
    /// Wakes up the thread when `power` or `immediate_exit` changed.
    changed: Condvar,
    immediate_exit: AtomicU8,
}

const NOT_CREATED: u64 = u64::MAX;

impl VcpuShared {
    pub fn new(id: u64) -> Self {
        VcpuShared {
            // As KVM does it: 16 vCPUs to a cluster.
            mpidr: 1 << 31 | (id & 0xf) | (id >> 4 & 0xff) << 8 | (id >> 12 & 0xff) << 16,
            hv_id: AtomicU64::new(NOT_CREATED),
            waiting: Mutex::default(),
            gic: Mutex::default(),
            power: Mutex::new(Power::On),
            changed: Condvar::new(),
            immediate_exit: AtomicU8::new(0),
        }
    }

    fn affinity(&self) -> u64 {
        self.mpidr & 0xff_ffff
    }

    fn id(&self) -> Option<u64> {
        Some(self.hv_id.load(Ordering::Acquire)).filter(|&id| id != NOT_CREATED)
    }

    fn request_exit(&self, val: u8) {
        self.immediate_exit.store(val, Ordering::SeqCst);
        if val == 0 {
            return;
        }
        if let Some(id) = self.id() {
            // SAFETY: passes one valid ID. Any thread may call this.
            unsafe { hv_vcpus_exit(&id, 1) };
        }
        // Taking the lock makes sure the thread is not between looking and waiting.
        drop(self.power.lock().unwrap());
        self.changed.notify_all();
    }

    pub fn set_redistributor(&self, offset: u32, value: u32) {
        set_entry(&mut self.gic.lock().unwrap().redistributor, offset, value);
    }

    pub fn get_redistributor(&self, offset: u32) -> u32 {
        get_entry(&self.gic.lock().unwrap().redistributor, offset)
    }

    pub fn set_icc(&self, reg: u16, value: u64) {
        set_entry(&mut self.gic.lock().unwrap().icc, reg, value);
    }

    pub fn get_icc(&self, reg: u16) -> u64 {
        get_entry(&self.gic.lock().unwrap().icc, reg)
    }
}

/// Registers that do not exist here read as zero.
fn get_entry<K: PartialEq, V: Copy + Default>(entries: &[(K, V)], key: K) -> V {
    let found = entries.iter().find(|(k, _)| *k == key);
    found.map_or_else(V::default, |(_, value)| *value)
}

fn set_entry<K: PartialEq, V>(entries: &mut Vec<(K, V)>, key: K, value: V) {
    match entries.iter_mut().find(|(k, _)| *k == key) {
        Some(entry) => entry.1 = value,
        None => entries.push((key, value)),
    }
}

impl VmShared {
    /// Finds a vCPU by its affinity, packed as in the low bits of MPIDR.
    pub fn vcpu_with_affinity(&self, affinity: u64) -> Result<Arc<VcpuShared>> {
        let vcpus = self.vcpus.lock().unwrap();
        let found = vcpus.iter().find(|vcpu| vcpu.affinity() == affinity);
        found.cloned().ok_or(crate::Error::new(libc::EINVAL))
    }
}

/// Why the guest was left.
#[derive(Debug)]
pub enum VcpuExit<'a> {
    /// The guest read from a device. The slice is for the answer.
    MmioRead(u64, &'a mut [u8]),
    /// The guest wrote to a device.
    MmioWrite(u64, &'a [u8]),
    /// The guest cannot run.
    FailEntry(u64, u32),
    /// The framework left the guest for no known reason.
    InternalError,
    /// The guest asked to shut down or reboot.
    SystemEvent(u32, &'a [u64]),
    /// A breakpoint was hit. Never returned.
    Debug(kvm_debug_exit_arch),
}

/// The part of KVM's structure of this name that Firecracker uses.
#[derive(Debug)]
pub struct KvmRun {
    /// Whether [`VcpuFd::run`] should return at once.
    pub immediate_exit: u8,
}

#[derive(Debug, Clone, Copy)]
struct MmioRead {
    register: u32,
    size: usize,
    sign_extend: bool,
    /// Whether the register is 64 bits wide.
    wide: bool,
}

/// A vCPU, or with [`VcpuFd::try_clone`] a handle for other threads to it.
#[derive(Debug)]
pub struct VcpuFd {
    vm: Arc<VmShared>,
    shared: Arc<VcpuShared>,
    run: KvmRun,
    exit: *const HvVcpuExit,
    mmio: [u8; 8],
    mmio_read: Option<MmioRead>,
    timer_offset: u64,
}

// SAFETY: `exit` belongs to the framework's vCPU, and only the thread that created that uses it.
unsafe impl Send for VcpuFd {}
// SAFETY: as above.
unsafe impl Sync for VcpuFd {}

impl Drop for VcpuFd {
    fn drop(&mut self) {
        // Handles for other threads do not have this.
        if !self.exit.is_null() {
            let id = self.shared.hv_id.swap(NOT_CREATED, Ordering::AcqRel);
            // SAFETY: the vCPU exists, and is dropped by the thread that created it.
            unsafe { hv_vcpu_destroy(id) };
        }
    }
}

impl VcpuFd {
    pub(crate) fn new(vm: Arc<VmShared>, shared: Arc<VcpuShared>) -> Self {
        VcpuFd {
            vm,
            shared,
            run: KvmRun { immediate_exit: 0 },
            exit: std::ptr::null(),
            mmio: [0; 8],
            mmio_read: None,
            timer_offset: 0,
        }
    }

    /// Returns a handle to this vCPU, which other threads can use to interrupt it.
    pub fn try_clone(&self) -> Result<VcpuFd> {
        Ok(VcpuFd::new(self.vm.clone(), self.shared.clone()))
    }

    /// Resets the vCPU. It starts powered off if `kvi` says so.
    pub fn vcpu_init(&self, kvi: &kvm_vcpu_init) -> Result<()> {
        let off = kvi.features[0] & 1 << KVM_ARM_VCPU_POWER_OFF != 0;
        *self.shared.power.lock().unwrap() = if off { Power::Off } else { Power::On };
        Ok(())
    }

    /// There is no feature that needs this.
    pub fn vcpu_finalize(&self, _feature: &c_int) -> Result<()> {
        err(libc::EINVAL)
    }

    /// No attribute is supported.
    pub fn has_device_attr(&self, _attr: &kvm_device_attr) -> Result<()> {
        err(libc::ENXIO)
    }

    /// No attribute is supported.
    pub fn set_device_attr(&self, _attr: &kvm_device_attr) -> Result<()> {
        err(libc::ENXIO)
    }

    /// Returns whether the vCPU is powered on. For one that runs already, this also reads its
    /// interrupt controller registers, which KVM lets any thread do later. Firecracker asks for the
    /// power state first whenever it saves a vCPU, but lists the registers only before a restore.
    pub fn get_mp_state(&self) -> Result<kvm_mp_state> {
        if self.shared.id().is_some() {
            self.read_gic_regs()?;
        }
        let mp_state = match *self.shared.power.lock().unwrap() {
            Power::Off => KVM_MP_STATE_STOPPED,
            Power::Starting { .. } | Power::On => KVM_MP_STATE_RUNNABLE,
        };
        Ok(kvm_mp_state { mp_state })
    }

    /// Powers the vCPU on or off.
    pub fn set_mp_state(&self, mp_state: kvm_mp_state) -> Result<()> {
        *self.shared.power.lock().unwrap() = match mp_state.mp_state {
            KVM_MP_STATE_RUNNABLE => Power::On,
            KVM_MP_STATE_STOPPED => Power::Off,
            _ => return err(libc::EINVAL),
        };
        Ok(())
    }

    /// Lists the registers that make up the state of the vCPU.
    pub fn get_reg_list(&self, reg_list: &mut RegList) -> Result<()> {
        let ids: Vec<u64> = match self.shared.id() {
            None => self.shared.waiting.lock().unwrap().keys().copied().collect(),
            Some(_) => {
                let system = SYS_REGS.iter().copied().chain(debug_regs());
                core_reg_ids()
                    .chain(system.map(sys_reg_id))
                    // The offset of the counter must be known before the timer is started.
                    .chain([TIMER_CNT, TIMER_CVAL, TIMER_CTL])
                    .filter(|&id| self.read(id).is_ok())
                    .collect()
            }
        };
        let capacity = reg_list.as_slice().len();
        if ids.len() > capacity {
            return err(libc::E2BIG);
        }
        *reg_list = RegList::from_entries(&ids).map_err(|_| crate::Error::new(libc::ENOMEM))?;
        Ok(())
    }

    /// Reads a register by KVM's ID.
    pub fn get_one_reg(&self, reg_id: u64, data: &mut [u8]) -> Result<usize> {
        let size = reg_size(reg_id);
        if data.len() < size {
            return err(libc::EINVAL);
        }
        let value = if reg_id == sys_reg_id(MPIDR_EL1) {
            u128::from(self.shared.mpidr)
        } else if self.shared.id().is_some() {
            self.read(reg_id)?
        } else {
            let waiting = self.shared.waiting.lock().unwrap();
            let Some(value) = waiting.get(&reg_id) else {
                return err(libc::ENOENT);
            };
            *value
        };
        data[..size].copy_from_slice(&value.to_le_bytes()[..size]);
        Ok(size)
    }

    /// Sets a register by KVM's ID.
    pub fn set_one_reg(&self, reg_id: u64, data: &[u8]) -> Result<usize> {
        let size = reg_size(reg_id);
        if data.len() < size {
            return err(libc::EINVAL);
        }
        if locate(reg_id).is_none() {
            return err(libc::ENOENT);
        }
        let mut value = [0; 16];
        value[..size].copy_from_slice(&data[..size]);
        let value = u128::from_le_bytes(value);
        if self.shared.id().is_some() {
            self.write(reg_id, value)?;
        } else {
            self.shared.waiting.lock().unwrap().insert(reg_id, value);
        }
        Ok(size)
    }

    fn id(&self) -> u64 {
        self.shared.hv_id.load(Ordering::Relaxed)
    }

    fn read(&self, id: u64) -> Result<u128> {
        let hv_id = self.id();
        let mut value = 0u64;
        // SAFETY: writes to valid places.
        let ret = unsafe {
            match locate(id).ok_or(crate::Error::new(libc::ENOENT))? {
                Reg::General(reg) | Reg::Status(reg) => hv_vcpu_get_reg(hv_id, reg, &mut value),
                Reg::System(reg) => hv_vcpu_get_sys_reg(hv_id, reg, &mut value),
                Reg::Vector(reg) => {
                    let mut value = 0u128;
                    check(hv_vcpu_get_simd_fp_reg(hv_id, reg, &mut value))?;
                    return Ok(value);
                }
                Reg::Counter => {
                    let offset = self.vm.timer_offset.load(Ordering::Relaxed);
                    return Ok(mach_absolute_time().wrapping_sub(offset).into());
                }
                Reg::Zero => 0,
            }
        };
        check(ret)?;
        Ok(value.into())
    }

    fn write(&self, id: u64, value: u128) -> Result<()> {
        let hv_id = self.id();
        // SAFETY: no memory is passed.
        let ret = unsafe {
            match locate(id).ok_or(crate::Error::new(libc::ENOENT))? {
                Reg::General(reg) | Reg::Status(reg) => hv_vcpu_set_reg(hv_id, reg, value as u64),
                // Identification registers are the same on all Macs with the same chip.
                Reg::System(_) if self.read(id).is_ok_and(|current| current == value) => 0,
                Reg::System(reg) => hv_vcpu_set_sys_reg(hv_id, reg, value as u64),
                Reg::Vector(reg) => set_simd_fp_reg(hv_id, reg, value),
                Reg::Counter => {
                    let offset = mach_absolute_time().wrapping_sub(value as u64);
                    self.vm.timer_offset.store(offset, Ordering::Relaxed);
                    0
                }
                Reg::Zero => 0,
            }
        };
        check(ret)
    }

    fn get(&self, reg: u32) -> Result<u64> {
        let mut value = 0;
        // SAFETY: writes to a valid place.
        check(unsafe { hv_vcpu_get_reg(self.id(), reg, &mut value) })?;
        Ok(value)
    }

    fn set(&self, reg: u32, value: u64) -> Result<()> {
        // SAFETY: no memory is passed.
        check(unsafe { hv_vcpu_set_reg(self.id(), reg, value) })
    }

    fn skip_instruction(&self) -> Result<()> {
        self.set(HV_REG_PC, self.get(HV_REG_PC)? + 4)
    }

    fn read_gic_regs(&self) -> Result<()> {
        let id = self.id();
        let mut regs = self.shared.gic.lock().unwrap();
        *regs = GicRegs::default();
        for offset in REDISTRIBUTOR_REGS {
            let mut value = 0;
            // SAFETY: writes to a valid place.
            if unsafe { hv_gic_get_redistributor_reg(id, offset, &mut value) } == 0 {
                regs.redistributor.push((offset, value as u32));
            }
        }
        for reg in ICC_REGS {
            let mut value = 0;
            // SAFETY: writes to a valid place.
            check(unsafe { hv_gic_get_icc_reg(id, reg, &mut value) })?;
            regs.icc.push((reg, value));
        }
        Ok(())
    }

    fn write_gic_regs(&self) -> Result<()> {
        let id = self.id();
        let regs = self.shared.gic.lock().unwrap();
        for &(offset, value) in &regs.redistributor {
            if REDISTRIBUTOR_REGS.contains(&offset) {
                // SAFETY: no memory is passed.
                check(unsafe { hv_gic_set_redistributor_reg(id, offset, value.into()) })?;
            }
        }
        for &(reg, value) in &regs.icc {
            // SAFETY: no memory is passed.
            let ret = unsafe { hv_gic_set_icc_reg(id, reg, value) };
            // Most of these two describes the hardware, and cannot be written.
            if ICC_REGS.contains(&reg) && reg != ICC_SRE_EL1 && reg != ICC_CTLR_EL1 {
                check(ret)?;
            }
        }
        Ok(())
    }

    /// Create the framework's vCPU, which must happen on the thread that runs it.
    fn create(&mut self) -> Result<()> {
        let mut id = 0;
        // SAFETY: writes to valid places. The configuration is optional.
        check(unsafe { hv_vcpu_create(&mut id, &mut self.exit, std::ptr::null_mut()) })?;
        self.shared.hv_id.store(id, Ordering::Release);
        self.timer_offset = 0;

        let system = |reg, change: fn(u64) -> u64| {
            let value = self.read(sys_reg_id(reg))? as u64;
            self.write(sys_reg_id(reg), change(value).into())
        };
        // KVM does not give a guest SME (nor would a snapshot have its state), or a PMU that was
        // not asked for.
        system(ID_AA64PFR1_EL1, |value| value & !(0xf << 24))?;
        system(ID_AA64DFR0_EL1, |value| value & !(0xf << 8))?;
        system(SCTLR_EL1, |_| SCTLR_RESET)?;
        self.write(sys_reg_id(MPIDR_EL1), self.shared.mpidr.into())?;

        let waiting = std::mem::take(&mut *self.shared.waiting.lock().unwrap());
        // The timer is last, because its deadline is relative to the counter.
        let timer = [TIMER_CNT, TIMER_CVAL, TIMER_CTL];
        for (id, value) in waiting.iter().filter(|(id, _)| !timer.contains(id)) {
            self.write(*id, *value)?;
        }
        for id in timer {
            if let Some(value) = waiting.get(&id) {
                self.write(id, *value)?;
            }
        }

        let mut created = self.vm.created.lock().unwrap();
        *created += 1;
        if *created == self.vm.vcpus.lock().unwrap().len() {
            self.vm.gic.lock().unwrap().restore_distributor()?;
            self.vm.all_created.notify_all();
        }
        drop(created);
        self.write_gic_regs()
    }

    fn wants_exit(&self) -> bool {
        self.shared.immediate_exit.load(Ordering::SeqCst) != 0
    }

    /// Wait until this vCPU is powered on and all others exist. Fails with `EINTR` if it should
    /// stop waiting.
    fn wait_until_runnable(&self) -> Result<()> {
        let total = self.vm.vcpus.lock().unwrap().len();
        let mut created = self.vm.created.lock().unwrap();
        while *created < total {
            if self.wants_exit() {
                return err(libc::EINTR);
            }
            let wait = Duration::from_millis(1);
            created = self.vm.all_created.wait_timeout(created, wait).unwrap().0;
        }
        drop(created);

        let mut power = self.shared.power.lock().unwrap();
        loop {
            if let Power::Starting { entry, argument } = *power {
                *power = Power::On;
                self.set(HV_REG_PC, entry)?;
                self.set(HV_REG_X0, argument)?;
                self.set(HV_REG_CPSR, PSTATE_EL1H_MASKED)?;
                self.write(sys_reg_id(SCTLR_EL1), SCTLR_RESET.into())?;
            }
            if self.wants_exit() {
                return err(libc::EINTR);
            }
            if *power == Power::On {
                return Ok(());
            }
            power = self.shared.changed.wait(power).unwrap();
        }
    }

    /// Runs the guest until it needs something that is not handled here. Fails with `EINTR` when
    /// another thread asked for it with [`VcpuFd::set_kvm_immediate_exit`].
    pub fn run(&mut self) -> Result<VcpuExit<'_>> {
        if self.exit.is_null() {
            self.create()?;
        }
        // Like KVM, finish the last device read before anything else, so that the registers are
        // complete if the vCPU is to be saved now.
        if let Some(read) = self.mmio_read.take() {
            self.finish_mmio_read(read)?;
        }
        loop {
            self.wait_until_runnable()?;
            let offset = self.vm.timer_offset.load(Ordering::Relaxed);
            if offset != self.timer_offset {
                // SAFETY: no memory is passed.
                check(unsafe { hv_vcpu_set_vtimer_offset(self.id(), offset) })?;
                self.timer_offset = offset;
            }
            // SAFETY: this thread created the vCPU. The framework wrote `exit` when it returns.
            let exit = unsafe {
                check(hv_vcpu_run(self.id()))?;
                *self.exit
            };
            match exit.reason {
                HV_EXIT_REASON_CANCELED => continue,
                // The interrupt controller takes care of the timer.
                HV_EXIT_REASON_VTIMER_ACTIVATED => {
                    // SAFETY: no memory is passed.
                    check(unsafe { hv_vcpu_set_vtimer_mask(self.id(), false) })?;
                    continue;
                }
                HV_EXIT_REASON_EXCEPTION => (),
                _ => return Ok(VcpuExit::InternalError),
            }
            let syndrome = exit.exception.syndrome;
            match syndrome >> 26 & 0x3f {
                // WFI or WFE. The framework waits for interrupts itself, so there is one now.
                0x01 => self.skip_instruction()?,
                // HVC
                0x16 => {
                    if let Some(event) = self.call()? {
                        return Ok(VcpuExit::SystemEvent(event, &[]));
                    }
                }
                // SMC
                0x17 => {
                    self.skip_instruction()?;
                    if let Some(event) = self.call()? {
                        return Ok(VcpuExit::SystemEvent(event, &[]));
                    }
                }
                // Access to a system register that the framework does not have.
                0x18 => {
                    let register = (syndrome >> 5 & 0x1f) as u32;
                    if syndrome & 1 != 0 && register != 31 {
                        self.set(HV_REG_X0 + register, 0)?;
                    }
                    self.skip_instruction()?;
                }
                // Instruction abort or data abort
                class @ (0x20 | 0x24) => {
                    let address = exit.exception.physical_address;
                    let missing = syndrome >> 2 & 0xf == 1;
                    let write = class == 0x24 && syndrome & 1 << 6 != 0;
                    if self.vm.memory.fault(address, missing, write)? == Fault::Retry {
                        continue;
                    }
                    if class == 0x20 {
                        return err(libc::ENOSYS);
                    }
                    if let Some(access) = self.device_access(syndrome, address)? {
                        return Ok(match access {
                            Access::Read(size) => {
                                VcpuExit::MmioRead(address, &mut self.mmio[..size])
                            }
                            Access::Write(size) => VcpuExit::MmioWrite(address, &self.mmio[..size]),
                        });
                    }
                }
                _ => {
                    let pc = self.get(HV_REG_PC)?;
                    eprintln!("Unexpected exit from the guest: {exit:x?} at {pc:#x}");
                    return Ok(VcpuExit::InternalError);
                }
            }
        }
    }

    /// Decode a guest access to a device, unless a registered eventfd is all it is for.
    fn device_access(&mut self, syndrome: u64, address: u64) -> Result<Option<Access>> {
        // A cache maintenance instruction. There is nothing to do for a device.
        if syndrome & 1 << 8 != 0 {
            self.skip_instruction()?;
            return Ok(None);
        }
        // An instruction that the processor does not describe, such as one that accesses two
        // registers. KVM cannot do these either.
        if syndrome & 1 << 24 == 0 {
            return err(libc::ENOSYS);
        }
        let size = 1 << (syndrome >> 22 & 3);
        let register = (syndrome >> 16 & 0x1f) as u32;
        if syndrome & 1 << 6 == 0 {
            self.mmio_read = Some(MmioRead {
                register,
                size,
                sign_extend: syndrome & 1 << 21 != 0,
                wide: syndrome & 1 << 15 != 0,
            });
            return Ok(Some(Access::Read(size)));
        }
        let value = if register == 31 {
            0
        } else {
            self.get(HV_REG_X0 + register)?
        };
        self.mmio = value.to_le_bytes();
        self.skip_instruction()?;
        if self.vm.notify(address, &self.mmio[..size]) {
            return Ok(None);
        }
        Ok(Some(Access::Write(size)))
    }

    fn finish_mmio_read(&mut self, read: MmioRead) -> Result<()> {
        let mut value = [0; 8];
        value[..read.size].copy_from_slice(&self.mmio[..read.size]);
        let mut value = u64::from_le_bytes(value);
        if read.sign_extend {
            let unused = 64 - read.size * 8;
            value = ((value << unused) as i64 >> unused) as u64;
            if !read.wide {
                value &= 0xffff_ffff;
            }
        }
        if read.register != 31 {
            self.set(HV_REG_X0 + read.register, value)?;
        }
        self.skip_instruction()
    }

    /// Handle a call to the hypervisor: PSCI, by which the guest controls the power of its vCPUs
    /// and of itself. Returns the event for the caller of `run`, if any.
    fn call(&self) -> Result<Option<u32>> {
        const NOT_SUPPORTED: i64 = -1;
        const INVALID_PARAMETERS: i64 = -2;
        const ALREADY_ON: i64 = -4;
        let result = match self.get(HV_REG_X0)? as u32 {
            // PSCI_VERSION: 1.1
            0x8400_0000 => 0x1_0001,
            // CPU_OFF
            0x8400_0002 => {
                *self.shared.power.lock().unwrap() = Power::Off;
                return Ok(None);
            }
            // CPU_ON
            0x8400_0003 | 0xc400_0003 => {
                let target = self.get(HV_REG_X0 + 1)? & 0xff_ffff;
                let entry = self.get(HV_REG_X0 + 2)?;
                let argument = self.get(HV_REG_X0 + 3)?;
                match self.vm.vcpu_with_affinity(target) {
                    Err(_) => INVALID_PARAMETERS,
                    Ok(vcpu) => {
                        let mut power = vcpu.power.lock().unwrap();
                        if *power == Power::Off {
                            *power = Power::Starting { entry, argument };
                            vcpu.changed.notify_all();
                            0
                        } else {
                            ALREADY_ON
                        }
                    }
                }
            }
            // AFFINITY_INFO
            0x8400_0004 | 0xc400_0004 => {
                let target = self.get(HV_REG_X0 + 1)? & 0xff_ffff;
                match self.vm.vcpu_with_affinity(target) {
                    Err(_) => INVALID_PARAMETERS,
                    Ok(vcpu) => i64::from(*vcpu.power.lock().unwrap() == Power::Off),
                }
            }
            // MIGRATE_INFO_TYPE: nothing to migrate
            0x8400_0006 => 2,
            // SYSTEM_OFF
            0x8400_0008 => return Ok(Some(KVM_SYSTEM_EVENT_SHUTDOWN)),
            // SYSTEM_RESET
            0x8400_0009 => return Ok(Some(KVM_SYSTEM_EVENT_RESET)),
            // PSCI_FEATURES
            0x8400_000a => match self.get(HV_REG_X0 + 1)? as u32 {
                0x8400_0000 | 0x8400_0002 | 0x8400_0003 | 0xc400_0003 | 0x8400_0004
                | 0xc400_0004 | 0x8400_0006 | 0x8400_0008 | 0x8400_0009 | 0x8400_000a
                | 0x8000_0000 => 0,
                _ => NOT_SUPPORTED,
            },
            // SMCCC_VERSION: 1.1
            0x8000_0000 => 0x1_0001,
            _ => NOT_SUPPORTED,
        };
        self.set(HV_REG_X0, result as u64)?;
        Ok(None)
    }

    /// Returns the part of the vCPU's state that is shared with other threads.
    pub fn get_kvm_run(&mut self) -> &mut KvmRun {
        self.run.immediate_exit = self.shared.immediate_exit.load(Ordering::SeqCst);
        &mut self.run
    }

    /// Makes [`VcpuFd::run`] return at once, if it is running or the next time.
    pub fn set_kvm_immediate_exit(&mut self, val: u8) {
        self.shared.request_exit(val);
    }
}

#[derive(Debug, Clone, Copy)]
enum Access {
    Read(usize),
    Write(usize),
}
