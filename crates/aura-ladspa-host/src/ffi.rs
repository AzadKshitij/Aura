//! The only `unsafe` in Aura: the LADSPA C ABI and a dynamic-loading host.
//!
//! This module is deliberately small and isolated. It lives in the separate
//! helper process (`aura-ladspa-host`), never in the app or in `aura-ai`, so a
//! plugin that faults corrupts a child process and not a take (D-19). It loads a
//! LADSPA shared library, picks a mono (one audio input, one audio output)
//! descriptor, runs a block of audio through it and returns the result.
//!
//! The audio contract mirrors the 48 kHz mono seam the adapter promises: the
//! caller passes finite `f32` samples and the same number comes back. Nothing
//! here allocates in Rust on behalf of the plugin beyond the port buffers, and
//! those buffers are kept stable and alive for the whole plugin lifetime.

use std::ffi::{CStr, c_char, c_ulong, c_void};
use std::path::Path;

/// Sample rate handed to `instantiate`, in Hz.
///
/// LADSPA passes it as C's `unsigned long`, which [`c_ulong`] spells on every
/// target: 32 bits on Windows MSVC even in a 64-bit build.
const RATE: c_ulong = 48_000;
/// Frames processed per `run` call. The probed plugin works in this size.
const BLOCK: usize = 480;
/// How many descriptor slots [`select_mono`] probes before giving up.
const MAX_DESCRIPTORS: c_ulong = 64;

// LADSPA port property bits (`LADSPA_PortDescriptor`).
const PORT_INPUT: i32 = 0x1;
const PORT_OUTPUT: i32 = 0x2;
const PORT_CONTROL: i32 = 0x4;
const PORT_AUDIO: i32 = 0x8;

// LADSPA port range hint bits (`LADSPA_PortRangeHintDescriptor`).
const BOUNDED_BELOW: i32 = 0x1;
const BOUNDED_ABOVE: i32 = 0x2;
const DEFAULT_0: i32 = 0x40;
const DEFAULT_1: i32 = 0x80;
const DEFAULT_100: i32 = 0x100;
const DEFAULT_440: i32 = 0x200;
const DEFAULT_MIN: i32 = 0x400;
const DEFAULT_MAX: i32 = 0x800;
const DEFAULT_LOW: i32 = 0x1000;
const DEFAULT_HIGH: i32 = 0x2000;
const DEFAULT_MEDIAN: i32 = 0x4000;

/// `LADSPA_PortRangeHint` as laid out in the C ABI.
#[repr(C)]
#[derive(Clone, Copy)]
struct LadspaPortRangeHint {
    hint_descriptor: i32,
    lower_bound: f32,
    upper_bound: f32,
}

/// `LADSPA_Descriptor` as laid out in the C ABI.
///
/// Every `unsigned long` in `ladspa.h` — `UniqueID`, `PortCount` and the sample
/// rate, port index and sample count the entry points take — is [`c_ulong`]
/// here, the Rust spelling of C's `unsigned long` on the target ABI (32 bits on
/// Windows MSVC even in a 64-bit build), so each call frame matches the callee's
/// expectation instead of relying on a callee that reads only the low half of a
/// register. Every field is part of the C layout even when this host never reads
/// it, so unused reads are expected.
#[repr(C)]
#[allow(dead_code)]
struct LadspaDescriptor {
    unique_id: c_ulong,
    label: *const c_char,
    properties: i32,
    name: *const c_char,
    maker: *const c_char,
    copyright: *const c_char,
    port_count: c_ulong,
    port_descriptors: *const i32,
    port_names: *const *const c_char,
    port_range_hints: *const LadspaPortRangeHint,
    implementation_data: *mut c_void,
    instantiate: Option<unsafe extern "C" fn(*const LadspaDescriptor, c_ulong) -> *mut c_void>,
    connect_port: Option<unsafe extern "C" fn(*mut c_void, c_ulong, *mut f32)>,
    activate: Option<unsafe extern "C" fn(*mut c_void)>,
    run: Option<unsafe extern "C" fn(*mut c_void, c_ulong)>,
    deactivate: Option<unsafe extern "C" fn(*mut c_void)>,
    cleanup: Option<unsafe extern "C" fn(*mut c_void)>,
}

/// What one port is and, for a control port, the value to give it.
#[derive(Clone, Copy)]
struct PortSpec {
    is_audio: bool,
    is_input: bool,
    is_output: bool,
    control_default: f32,
}

/// The subset of a descriptor this host needs, copied out while the library is
/// loaded so the calls below never depend on a descriptor pointer being valid
/// after a reload (it stays valid here, but copying keeps it explicit).
struct Plugin {
    descriptor: *const LadspaDescriptor,
    instantiate: unsafe extern "C" fn(*const LadspaDescriptor, c_ulong) -> *mut c_void,
    connect_port: unsafe extern "C" fn(*mut c_void, c_ulong, *mut f32),
    activate: Option<unsafe extern "C" fn(*mut c_void)>,
    run: unsafe extern "C" fn(*mut c_void, c_ulong),
    deactivate: Option<unsafe extern "C" fn(*mut c_void)>,
    cleanup: Option<unsafe extern "C" fn(*mut c_void)>,
}

impl Plugin {
    /// Copy the callable fields out of `descriptor`, failing when a required
    /// entry point (instantiate, connect_port, run) is absent.
    ///
    /// # Safety
    /// `descriptor` must be a non-null descriptor returned by the plugin's
    /// `ladspa_descriptor` and must stay valid while the plugin runs.
    unsafe fn from_descriptor(descriptor: *const LadspaDescriptor) -> Option<Self> {
        // SAFETY: the caller guarantees `descriptor` is non-null and valid.
        let desc = unsafe { &*descriptor };
        Some(Self {
            descriptor,
            instantiate: desc.instantiate?,
            connect_port: desc.connect_port?,
            run: desc.run?,
            activate: desc.activate,
            deactivate: desc.deactivate,
            cleanup: desc.cleanup,
        })
    }
}

/// Owns a plugin instance and tears it down on every exit path.
struct Instance {
    handle: *mut c_void,
    activated: bool,
    deactivate: Option<unsafe extern "C" fn(*mut c_void)>,
    cleanup: Option<unsafe extern "C" fn(*mut c_void)>,
}

impl Drop for Instance {
    fn drop(&mut self) {
        if self.handle.is_null() {
            return;
        }
        // SAFETY: `handle` came from this plugin's instantiate and is non-null;
        // the port buffers outlive this drop (they are declared first).
        unsafe {
            if self.activated
                && let Some(deactivate) = self.deactivate
            {
                deactivate(self.handle);
            }
            if let Some(cleanup) = self.cleanup {
                cleanup(self.handle);
            }
        }
    }
}

/// Run `input` (48 kHz mono, finite) through the mono LADSPA plugin at `dll`.
///
/// Returns exactly `input.len()` samples. Every failure is a message, never a
/// panic, so the helper's `main` can report it and exit cleanly.
pub fn process(dll: &Path, input: &[f32]) -> Result<Vec<f32>, String> {
    if input.is_empty() {
        return Ok(Vec::new());
    }

    // SAFETY: loading a foreign shared library. The plugin crashes or hangs are
    // contained because this runs in the dedicated helper process.
    let library = unsafe { libloading::Library::new(dll) }
        .map_err(|error| format!("cannot load LADSPA plugin `{}`: {error}", dll.display()))?;

    let result = process_loaded(&library, dll, input);

    // The library is deliberately never unloaded: the DeepFilterNet plugin
    // crashes when its DLL is unloaded while the process is still alive, and this
    // helper is short lived, so the OS reclaims the mapping at process exit. The
    // leak keeps a plugin teardown bug inside the child on every path, success or
    // error, instead of turning a finished take into a crash.
    std::mem::forget(library);
    result
}

/// The body of [`process`], split out so the library is leaked on every exit.
fn process_loaded(
    library: &libloading::Library,
    dll: &Path,
    input: &[f32],
) -> Result<Vec<f32>, String> {
    // SAFETY: `ladspa_descriptor` is the LADSPA entry point; the symbol's type
    // matches the LADSPA_Descriptor_Function signature (index -> descriptor).
    // The borrow ends with this block so the library can be leaked by the caller.
    let descriptor_fn: unsafe extern "C" fn(c_ulong) -> *const LadspaDescriptor = {
        let symbol: libloading::Symbol<
            '_,
            unsafe extern "C" fn(c_ulong) -> *const LadspaDescriptor,
        > = unsafe { library.get(b"ladspa_descriptor\0") }.map_err(|error| {
            format!(
                "`{}` has no `ladspa_descriptor` entry point: {error}",
                dll.display()
            )
        })?;
        *symbol
    };

    // SAFETY: descriptor_fn is the plugin's own entry point; a returned pointer
    // is non-null for a real descriptor and the library stays loaded below.
    let descriptor = unsafe { select_mono(descriptor_fn) }?.ok_or_else(|| {
        format!(
            "`{}` exposes no LADSPA plugin with an audio input and output",
            dll.display()
        )
    })?;

    // SAFETY: `descriptor` is non-null and owned by the still-loaded library.
    let plugin = unsafe { Plugin::from_descriptor(descriptor) }
        .ok_or_else(|| "the LADSPA descriptor is missing a required function".to_string())?;

    // SAFETY: same descriptor; the port arrays live in the library's static data.
    let specs = unsafe { read_ports(descriptor) };

    // One stable buffer per port, allocated before anything is connected and
    // declared before the instance so it outlives instantiate, run, deactivate
    // and cleanup. Audio ports get a block; control ports get one value.
    let mut buffers: Vec<Vec<f32>> = specs
        .iter()
        .map(|spec| {
            if spec.is_audio {
                vec![0.0f32; BLOCK]
            } else {
                vec![spec.control_default]
            }
        })
        .collect();

    // SAFETY: instantiate may allocate plugin state; the call is the plugin's
    // own entry point and `descriptor` stays valid.
    let handle = unsafe { (plugin.instantiate)(plugin.descriptor, RATE) };
    let mut instance = Instance {
        handle,
        activated: false,
        deactivate: plugin.deactivate,
        cleanup: plugin.cleanup,
    };
    if instance.handle.is_null() {
        return Err("the LADSPA plugin refused to instantiate at 48 kHz".to_string());
    }

    // Connect every port to its stable buffer. All buffers are allocated above,
    // so their addresses do not move as the loop connects them one by one.
    for (index, buffer) in buffers.iter_mut().enumerate() {
        // SAFETY: `handle` is a live instance from this plugin and `buffer`'s
        // allocation is stable and outlives the instance (see drop order above).
        unsafe { (plugin.connect_port)(instance.handle, index as c_ulong, buffer.as_mut_ptr()) };
    }

    if let Some(activate) = plugin.activate {
        // SAFETY: `handle` is a live instance from this plugin.
        unsafe { activate(instance.handle) };
        instance.activated = true;
    }

    let input_ports: Vec<usize> = specs
        .iter()
        .enumerate()
        .filter(|(_, spec)| spec.is_audio && spec.is_input)
        .map(|(index, _)| index)
        .collect();
    let output_ports: Vec<usize> = specs
        .iter()
        .enumerate()
        .filter(|(_, spec)| spec.is_audio && spec.is_output)
        .map(|(index, _)| index)
        .collect();
    if output_ports.is_empty() {
        return Err("the LADSPA plugin has no audio output port".to_string());
    }
    let outputs = output_ports.len() as f32;

    let mut output = Vec::with_capacity(input.len());
    let mut offset = 0;
    while offset < input.len() {
        let count = (input.len() - offset).min(BLOCK);

        // Copy this block into every audio input buffer, zero-padding the last.
        for &port in &input_ports {
            let buffer = &mut buffers[port];
            buffer[..count].copy_from_slice(&input[offset..offset + count]);
            for sample in &mut buffer[count..] {
                *sample = 0.0;
            }
        }

        // SAFETY: `handle` is live, all ports are connected, and `count <= BLOCK`
        // fits every audio buffer.
        unsafe { (plugin.run)(instance.handle, count as c_ulong) };

        // Read the block back out of every audio output buffer, averaging when
        // there is more than one (the fallback for a stereo-only plugin).
        let mut block = vec![0.0f32; count];
        for &port in &output_ports {
            for (sum, &sample) in block.iter_mut().zip(&buffers[port][..count]) {
                *sum += sample;
            }
        }
        output.extend(block.into_iter().map(|sum| sum / outputs));

        offset += count;
    }

    if output.iter().any(|sample| !sample.is_finite()) {
        return Err("the LADSPA plugin produced a non-finite sample".to_string());
    }

    // `instance` drops here, running deactivate and cleanup before the buffers
    // it was connected to are freed. The library outlives it (the caller leaks
    // it), so every function pointer stays valid through cleanup.
    Ok(output)
}

/// Pick the mono descriptor: the first with exactly one audio input and one
/// audio output, else the first with at least one of each. Returns `None` when
/// no descriptor has both.
///
/// # Safety
/// `descriptor_fn` must be the plugin's `ladspa_descriptor` entry point and its
/// descriptors must stay valid while they are inspected.
unsafe fn select_mono(
    descriptor_fn: unsafe extern "C" fn(c_ulong) -> *const LadspaDescriptor,
) -> Result<Option<*const LadspaDescriptor>, String> {
    let mut mono = None;
    let mut any = None;
    for index in 0..MAX_DESCRIPTORS {
        // SAFETY: the LADSPA contract returns null once the index is past the
        // last descriptor, so this is a valid query for any index.
        let descriptor = unsafe { descriptor_fn(index) };
        if descriptor.is_null() {
            continue;
        }
        // SAFETY: `descriptor` is non-null and owned by the loaded library.
        let specs = unsafe { read_ports(descriptor) };
        let inputs = specs
            .iter()
            .filter(|spec| spec.is_audio && spec.is_input)
            .count();
        let outputs = specs
            .iter()
            .filter(|spec| spec.is_audio && spec.is_output)
            .count();
        if inputs >= 1 && outputs >= 1 {
            if any.is_none() {
                any = Some(descriptor);
            }
            if inputs == 1 && outputs == 1 {
                mono = Some(descriptor);
                break;
            }
        }
    }
    Ok(mono.or(any))
}

/// Read the port flags, names and range hints of a descriptor.
///
/// # Safety
/// `descriptor` must be a valid descriptor whose port descriptors are readable.
/// `PortNames` and `PortRangeHints` are treated as optional: `ladspa.h` allows a
/// plugin to leave either null, so neither is dereferenced without a check.
unsafe fn read_ports(descriptor: *const LadspaDescriptor) -> Vec<PortSpec> {
    // SAFETY: the caller guarantees `descriptor` is valid.
    let desc = unsafe { &*descriptor };
    let count = desc.port_count as usize;
    let mut specs = Vec::with_capacity(count);
    for index in 0..count {
        // SAFETY: `port_descriptors` holds `port_count` entries by the LADSPA
        // contract, and `index < count`.
        let flags = unsafe { *desc.port_descriptors.add(index) };
        // SAFETY: `port_names`, when non-null, is an array of `port_count` C
        // string pointers by the LADSPA contract and `index < count`; a null
        // array means the plugin names no port, and a null entry means "no
        // name".
        let name = if desc.port_names.is_null() {
            String::new()
        } else {
            // SAFETY: as above; the array has `count` entries and this index is
            // in range.
            let pointer = unsafe { *desc.port_names.add(index) };
            if pointer.is_null() {
                String::new()
            } else {
                // SAFETY: a non-null entry points at a NUL-terminated C string.
                unsafe { CStr::from_ptr(pointer) }
                    .to_string_lossy()
                    .into_owned()
            }
        };
        // SAFETY: `port_range_hints`, when non-null, holds `port_count` entries
        // by the LADSPA contract and `index < count`; a plugin that omits the
        // array gets the neutral hint (no bounds, no default), never a null
        // read.
        let hint = if desc.port_range_hints.is_null() {
            LadspaPortRangeHint {
                hint_descriptor: 0,
                lower_bound: 0.0,
                upper_bound: 0.0,
            }
        } else {
            // SAFETY: as above; the array has `count` entries and this index is
            // in range.
            unsafe { *desc.port_range_hints.add(index) }
        };
        let is_audio = flags & PORT_AUDIO != 0;
        let is_input = flags & PORT_INPUT != 0;
        let is_output = flags & PORT_OUTPUT != 0;
        let is_control = flags & PORT_CONTROL != 0;
        let control_default = if is_control {
            control_default(&name, &hint)
        } else {
            0.0
        };
        specs.push(PortSpec {
            is_audio,
            is_input,
            is_output,
            control_default,
        });
    }
    specs
}

/// The value to give a control port before running.
///
/// The probed DeepFilterNet plugin wants full attenuation on
/// `Attenuation Limit (dB)`; the adapter applies the wet/dry amount, so here it
/// stays wide open at `100 dB`. Every other port follows its range hint.
fn control_default(name: &str, hint: &LadspaPortRangeHint) -> f32 {
    if name.contains("Attenuation Limit") {
        return 100.0;
    }
    let descriptor = hint.hint_descriptor;
    if descriptor & DEFAULT_100 != 0 {
        100.0
    } else if descriptor & DEFAULT_1 != 0 {
        1.0
    } else if descriptor & DEFAULT_440 != 0 {
        440.0
    } else if descriptor & DEFAULT_MIN != 0 {
        hint.lower_bound
    } else if descriptor & DEFAULT_MAX != 0 {
        hint.upper_bound
    } else if descriptor & DEFAULT_LOW != 0 {
        hint.lower_bound
    } else if descriptor & DEFAULT_HIGH != 0 {
        hint.upper_bound
    } else if descriptor & DEFAULT_MEDIAN != 0 {
        (hint.lower_bound + hint.upper_bound) / 2.0
    } else if descriptor & DEFAULT_0 != 0 {
        0.0
    } else if descriptor & BOUNDED_BELOW != 0 {
        hint.lower_bound
    } else if descriptor & BOUNDED_ABOVE != 0 {
        hint.upper_bound
    } else {
        0.0
    }
}
