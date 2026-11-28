// Translated from viogpu-wddm common/viogpu_pnp_fixup.cpp, which carries:
//
// Copyright (C) 2026 Turing Software, LLC
//
// Redistribution and use in source and binary forms, with or without
// modification, are permitted provided that the following conditions
// are met :
// 1. Redistributions of source code must retain the above copyright
//    notice, this list of conditions and the following disclaimer.
// 2. Redistributions in binary form must reproduce the above copyright
//    notice, this list of conditions and the following disclaimer in the
//    documentation and / or other materials provided with the distribution.
// 3. Neither the names of the copyright holders nor the names of their contributors
//    may be used to endorse or promote products derived from this software
//    without specific prior written permission.
// THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS ``AS IS'' AND
// ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
// IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
// ARE DISCLAIMED.IN NO EVENT SHALL THE COPYRIGHT HOLDERS OR CONTRIBUTORS BE LIABLE
// FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
// DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS
// OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION)
// HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT
// LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY
// OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF
// SUCH DAMAGE.

//! Makes dxgkrnl accept a VirtIO GPU without a VGA class code as the POST device.
//!
//! dxgkrnl picks the POST device in its AddDevice (DpiFdoDetectPostDevice): it asks the PDO for
//! its boot configuration (IRP_MN_QUERY_RESOURCES) and wants a memory resource which contains
//! the boot framebuffer. The other way in is PCI class 03/00. A virtio-gpu-pci device (class
//! 03/80) with a firmware framebuffer in guest RAM passes neither, no adapter is the POST
//! device, and the Basic Display Driver keeps the boot framebuffer as the primary display next
//! to ours. The Basic Render Driver is then DXGI adapter 0 and everything which uses the
//! default adapter renders in software.
//!
//! The framebuffer can not be put into a BAR on the host, so the bus driver's answer is
//! extended instead: its IRP_MJ_PNP dispatch is replaced from our AddDevice until our
//! StartDevice, which covers dxgkrnl's one query, and the boot framebuffer is appended to the
//! resource list of our own PDO.

use core::{
    ffi::c_void,
    mem::{offset_of, size_of, transmute, zeroed},
    ptr::{copy_nonoverlapping, null_mut},
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering},
};

use winresult::{NtStatus, STATUS};

use wdk::wdm::*;

/// The enumerator's own IRP_MJ_PNP dispatch. It is not cleared on removal: a thread which
/// entered the hook before it was taken out still forwards through it.
static ORIGINAL: AtomicPtr<()> = AtomicPtr::new(null_mut());
/// The driver object whose dispatch is replaced, null when it is not. It stays set while the
/// hook is still in the chain under a dispatch of another driver, so it is not put in twice.
static DRIVER: AtomicPtr<DRIVER_OBJECT> = AtomicPtr::new(null_mut());
/// Threads inside the hook; `remove` waits for them, so that unloading does not pull the code
/// from under them.
static INSIDE: AtomicU32 = AtomicU32::new(0);
/// The PDO whose boot configuration the boot framebuffer was added to: that adapter is the POST
/// device without being a VGA one. There is one boot framebuffer, so no other adapter gets it.
static ADDED_TO: AtomicPtr<DEVICE_OBJECT> = AtomicPtr::new(null_mut());
/// The replaced dispatch is shared by every device of the enumerator; only this one is ours.
static PDO: AtomicPtr<DEVICE_OBJECT> = AtomicPtr::new(null_mut());
/// Our own query on its way down through the replaced dispatch.
static INJECTED: AtomicPtr<IRP> = AtomicPtr::new(null_mut());

const TAG: u32 = u32::from_ne_bytes(*b"VIRT");
/// IRP_MN_QUERY_RESOURCES: "it allocates a CM_RESOURCE_LIST from paged memory"
const POOL_FLAG_PAGED: u64 = 0x100;

const SYSTEM_BOOT_GRAPHICS_INFORMATION: u32 = 0x7e;
const SYSTEM_PIXEL_FORMAT_R8G8B8: u32 = 1;
const SYSTEM_PIXEL_FORMAT_R8G8B8X8: u32 = 2;
const SYSTEM_PIXEL_FORMAT_B8G8R8: u32 = 3;
const SYSTEM_PIXEL_FORMAT_B8G8R8X8: u32 = 4;

/// A CmResourceTypeDeviceSpecific descriptor is followed by DataSize bytes of its own, and is
/// the last one of its list.
const CM_RESOURCE_TYPE_DEVICE_SPECIFIC: u32 = 5;

#[repr(C)]
struct SystemBootGraphicsInformation {
    frame_buffer: i64,
    width: u32,
    height: u32,
    pixel_stride: u32,
    flags: u32,
    format: u32,
    display_rotation: u32,
}

unsafe extern "C" {
    fn ZwQuerySystemInformation(class: u32, info: *mut c_void, length: u32, return_length: *mut u32) -> u32;
}

// IoGetCurrentIrpStackLocation and IoSetCompletionRoutine are inline functions in wdm.h, so
// they are redone here on the generated structures. These are the offsets dxgkrnl itself uses
// on arm64 and x64; a mismatch must not build.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<IO_STACK_LOCATION>() == 0x48);
    assert!(offset_of!(IO_STACK_LOCATION, CompletionRoutine) == 0x38);
    assert!(offset_of!(IRP, Tail) + 0x40 == 0xb8);
    assert!(offset_of!(IRP, IoStatus) == 0x30);
    assert!(size_of::<CM_PARTIAL_RESOURCE_DESCRIPTOR>() == 0x14);
    assert!(offset_of!(CM_FULL_RESOURCE_DESCRIPTOR, PartialResourceList) + offset_of!(CM_PARTIAL_RESOURCE_LIST, PartialDescriptors) == 0x10);
    assert!(offset_of!(CM_RESOURCE_LIST, List) == 4);
};

unsafe fn current_stack_location(irp: *mut IRP) -> *mut IO_STACK_LOCATION {
    unsafe { (*irp).Tail.Overlay.__bindgen_anon_2.__bindgen_anon_1.CurrentStackLocation }
}

// IO_STATUS_BLOCK starts with the union of Status and Pointer.
unsafe fn irp_status(irp: *mut IRP) -> *mut NTSTATUS {
    unsafe { (&raw mut (*irp).IoStatus).cast() }
}

fn pnp_slot(driver: *mut DRIVER_OBJECT) -> &'static AtomicPtr<()> {
    unsafe { AtomicPtr::from_ptr((&raw mut (*driver).MajorFunction[IRP_MJ_PNP as usize]).cast()) }
}

unsafe fn forward(device: *mut DEVICE_OBJECT, irp: *mut IRP) -> NTSTATUS {
    let original: unsafe extern "C" fn(*mut DEVICE_OBJECT, *mut IRP) -> NTSTATUS = unsafe { transmute(ORIGINAL.load(Ordering::Acquire)) };
    unsafe { original(device, irp) }
}

/// The physical range `[start, end)` dxgkrnl looks for.
fn boot_framebuffer() -> Option<(u64, u64)> {
    let mut info: SystemBootGraphicsInformation = unsafe { zeroed() };
    let status = NtStatus::from(unsafe { ZwQuerySystemInformation(SYSTEM_BOOT_GRAPHICS_INFORMATION, (&raw mut info).cast(), size_of::<SystemBootGraphicsInformation>() as _, null_mut()) });
    if !status.is_success() {
        return None;
    }
    let pixel_bytes = match info.format {
        SYSTEM_PIXEL_FORMAT_R8G8B8 | SYSTEM_PIXEL_FORMAT_B8G8R8 => 3,
        SYSTEM_PIXEL_FORMAT_R8G8B8X8 | SYSTEM_PIXEL_FORMAT_B8G8R8X8 => 4,
        _ => return None,
    };
    let start = info.frame_buffer as u64;
    let length = info.height as u64 * info.pixel_stride as u64 * pixel_bytes;
    if start == 0 || length == 0 {
        return None;
    }
    Some((start, start + length))
}

/// Returns `list` or its replacement with the boot framebuffer in one more full descriptor.
/// The list belongs to the sender of the query, which frees it with ExFreePool, so it is
/// allocated from the pool directly.
unsafe fn with_boot_framebuffer(device: *mut DEVICE_OBJECT, list: *mut CM_RESOURCE_LIST) -> *mut CM_RESOURCE_LIST {
    let Some((fb_start, fb_end)) = boot_framebuffer() else {
        debug!("pnp fixup: no boot framebuffer");
        return list;
    };

    unsafe {
        let mut full: *mut CM_FULL_RESOURCE_DESCRIPTOR = (&raw mut (*list).List).cast();
        for _ in 0..(*list).Count {
            let partial: *mut CM_PARTIAL_RESOURCE_DESCRIPTOR = (&raw mut (*full).PartialResourceList.PartialDescriptors).cast();
            let count = (*full).PartialResourceList.Count as usize;
            let mut trailing = 0usize;
            for i in 0..count {
                let desc = partial.add(i);
                let ty = (*desc).Type as u32;
                if ty == CM_RESOURCE_TYPE_DEVICE_SPECIFIC {
                    // DeviceSpecificData.DataSize, after Type, ShareDisposition and Flags
                    trailing = desc.cast::<u8>().add(4).cast::<u32>().read_unaligned() as usize;
                    continue;
                }
                if ty != CmResourceTypeMemory && ty != CmResourceTypeMemoryLarge {
                    continue;
                }
                let mut start = 0u64;
                let length = RtlCmDecodeMemIoResource(desc, &mut start);
                if fb_start >= start && fb_end <= start + length {
                    return list;
                }
            }
            full = partial.add(count).cast::<u8>().add(trailing).cast();
        }

        let size = full as usize - list as usize;
        let new: *mut CM_RESOURCE_LIST = ExAllocatePool2(POOL_FLAG_PAGED, (size + size_of::<CM_FULL_RESOURCE_DESCRIPTOR>()) as _, TAG).cast();
        if new.is_null() {
            return list;
        }
        copy_nonoverlapping(list.cast::<u8>(), new.cast::<u8>(), size);

        let mut full: CM_FULL_RESOURCE_DESCRIPTOR = zeroed();
        full.PartialResourceList.Version = 1;
        full.PartialResourceList.Revision = 1;
        full.PartialResourceList.Count = 1;
        let desc = (&raw mut full.PartialResourceList.PartialDescriptors).cast::<CM_PARTIAL_RESOURCE_DESCRIPTOR>();
        if !NtStatus::from(RtlCmEncodeMemIoResource(desc, CmResourceTypeMemory as _, fb_end - fb_start, fb_start)).is_success()
            && !NtStatus::from(RtlCmEncodeMemIoResource(desc, CmResourceTypeMemoryLarge as _, fb_end - fb_start, fb_start)).is_success()
        {
            ExFreePool(new.cast());
            return list;
        }
        new.cast::<u8>().add(size).cast::<CM_FULL_RESOURCE_DESCRIPTOR>().write_unaligned(full);
        (*new).Count += 1;

        ExFreePool(list.cast());
        ADDED_TO.store(device, Ordering::Release);
        debug!("pnp fixup: boot framebuffer {:#x}..{:#x} added to the boot configuration", fb_start, fb_end);
        new
    }
}

unsafe extern "C" fn query_complete(_device: PDEVICE_OBJECT, _irp: PIRP, context: PVOID) -> NTSTATUS {
    unsafe { KeSetEvent(context.cast(), IO_NO_INCREMENT as _, false as _); }
    // The IRP stays ours: the sender reads its status and frees it.
    STATUS::MORE_PROCESSING_REQUIRED.to_u32()
}

/// Asks the enumerator for the boot configuration of `device` with an IRP of our own. The
/// result is read from the IRP, not from an IO_STATUS_BLOCK filled in by the I/O manager's
/// APC, which can be deferred past our return inside PnP enumeration.
unsafe fn query_boot_resources(device: *mut DEVICE_OBJECT) -> Option<*mut CM_RESOURCE_LIST> {
    unsafe {
        let irp = IoAllocateIrp((*device).StackSize, false as _);
        if irp.is_null() {
            return None;
        }
        // One at a time: the hook tells our query from the sender's by this pointer.
        if INJECTED.compare_exchange(null_mut(), irp, Ordering::AcqRel, Ordering::Acquire).is_err() {
            IoFreeIrp(irp);
            return None;
        }

        let mut event: KEVENT = zeroed();
        KeInitializeEvent(&mut event, EVENT_TYPE::NotificationEvent, false as _);

        // A bus driver without a boot configuration completes the IRP with the status it
        // came with.
        *irp_status(irp) = STATUS::NOT_SUPPORTED.to_u32();
        (*irp).IoStatus.Information = 0;

        let next = current_stack_location(irp).sub(1);
        (*next).MajorFunction = IRP_MJ_PNP as _;
        (*next).MinorFunction = IRP_MN_QUERY_RESOURCES as _;
        (*next).CompletionRoutine = Some(query_complete);
        (*next).Context = (&raw mut event).cast();
        (*next).Control = (SL_INVOKE_ON_SUCCESS | SL_INVOKE_ON_ERROR | SL_INVOKE_ON_CANCEL) as _;

        IofCallDriver(device, irp);
        KeWaitForSingleObject((&raw mut event).cast(), KWAIT_REASON::Executive, MODE::KernelMode.0 as _, false as _, null_mut());

        let status = NtStatus::from(*irp_status(irp));
        let list = (*irp).IoStatus.Information as *mut CM_RESOURCE_LIST;
        INJECTED.store(null_mut(), Ordering::Release);
        IoFreeIrp(irp);

        (status.is_success() && !list.is_null()).then_some(list)
    }
}

unsafe extern "C" fn dispatch_pnp(device: *mut DEVICE_OBJECT, irp: *mut IRP) -> NTSTATUS {
    INSIDE.fetch_add(1, Ordering::AcqRel);
    let status = unsafe { dispatch_pnp_inner(device, irp) };
    INSIDE.fetch_sub(1, Ordering::AcqRel);
    status
}

unsafe fn dispatch_pnp_inner(device: *mut DEVICE_OBJECT, irp: *mut IRP) -> NTSTATUS {
    unsafe {
        let stack = current_stack_location(irp);
        if device != PDO.load(Ordering::Acquire)
            || irp == INJECTED.load(Ordering::Acquire)
            || (*stack).MinorFunction as u32 != IRP_MN_QUERY_RESOURCES
        {
            return forward(device, irp);
        }

        // Without a list from the enumerator there is nothing to extend, and the query is
        // answered as if the dispatch were not replaced.
        let Some(list) = query_boot_resources(device) else {
            debug!("pnp fixup: no boot configuration");
            return forward(device, irp);
        };

        (*irp).IoStatus.Information = with_boot_framebuffer(device, list) as _;
        *irp_status(irp) = STATUS::SUCCESS.to_u32();
        IofCompleteRequest(irp, IO_NO_INCREMENT as _);
        STATUS::SUCCESS.to_u32()
    }
}

/// Called from AddDevice, which dxgkrnl calls before it looks for the POST device.
pub unsafe fn install(pdo: *mut DEVICE_OBJECT) {
    let driver = unsafe { (*pdo).DriverObject };
    let slot = pnp_slot(driver);
    let hook = dispatch_pnp as *mut ();

    // Another adapter has the boot framebuffer already
    let added_to = ADDED_TO.load(Ordering::Acquire);
    if !added_to.is_null() && added_to != pdo {
        debug!("pnp fixup: the boot framebuffer went to another adapter");
        return;
    }

    PDO.store(pdo, Ordering::Release);

    // Still in the chain, maybe under another driver's dispatch: saving that one as ours
    // would make the two call each other.
    if !DRIVER.load(Ordering::Acquire).is_null() {
        return;
    }
    let current = slot.load(Ordering::Acquire);
    if current == hook {
        return;
    }
    ORIGINAL.store(current, Ordering::Release);
    DRIVER.store(driver, Ordering::Release);
    slot.store(hook, Ordering::Release);
    debug!("pnp fixup: installed");
}

/// Called from StartDevice, RemoveDevice and Unload at PASSIVE_LEVEL: the first of them takes
/// the hook out, and each waits for the threads still inside it.
pub fn remove() {
    PDO.store(null_mut(), Ordering::Release);

    let driver = DRIVER.load(Ordering::Acquire);
    if !driver.is_null() {
        // A dispatch put on top of ours can not be unlinked, and writing the saved one back
        // would drop it from the chain. Ours then stays in it and forwards everything; DRIVER
        // stays set, so the next call tries again.
        match pnp_slot(driver).compare_exchange(dispatch_pnp as *mut (), ORIGINAL.load(Ordering::Acquire), Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                DRIVER.store(null_mut(), Ordering::Release);
                debug!("pnp fixup: removed");
            },
            Err(_) => error!("pnp fixup: IRP_MJ_PNP was replaced again by another driver, leaving it"),
        }
    }

    // A forwarded IRP can take as long as the bus driver does.
    while INSIDE.load(Ordering::Acquire) != 0 {
        let mut interval: LARGE_INTEGER = unsafe { zeroed() };
        interval.QuadPart = -10_000; // 1 ms, relative
        unsafe { KeDelayExecutionThread(MODE::KernelMode.0 as _, false as _, &mut interval); }
    }
}

/// Whether the boot framebuffer was added to the boot configuration of `pdo`, which makes that
/// adapter the POST device although it is not a VGA one.
pub fn added_boot_framebuffer(pdo: *mut DEVICE_OBJECT) -> bool {
    !pdo.is_null() && ADDED_TO.load(Ordering::Acquire) == pdo
}
