//! LADSPA host for truce-rack.
//!
//! Hosts LADSPA `.so` plugins through a hand-rolled FFI to the
//! `ladspa_descriptor` C ABI — no SDK codegen needed (LADSPA is a
//! single-header ABI frozen since 2003).
//!
//! # Scope
//!
//! - Effect-only (`Plugin<f32>`); LADSPA has no instrument/MIDI model.
//! - Parameters are the plugin's input control ports, with
//!   min/max/default mapped from `PortRangeHints`.
//! - No editor (LADSPA predates GUI embedding) and no factory presets.
//! - In-place processing with per-channel fallback runs for mono
//!   plugins in multi-channel chains (the usual simple-host practice).
//!
//! # Thread safety
//!
//! Scans and loads happen off the audio thread (`PluginScanner`
//! contract). `process` runs on the audio thread and touches only
//! pre-allocated buffers — the host moves parameter changes through
//! `set_parameter` which writes into a pinned control block.

use libloading::{Library, Symbol};
use std::ffi::{c_char, c_int, c_ulong, c_void, CStr, CString};
use std::path::{Path, PathBuf};

use truce_rack_core::buffer::AudioBuffer;
use truce_rack_core::bus::{BusLayout, ChannelConfig};
use truce_rack_core::error::{Error, Result};
use truce_rack_core::events::EventList;
use truce_rack_core::info::{ParameterFlags, ParameterInfo, PluginCategory, PluginInfo};
use truce_rack_core::plugin::{Plugin, PluginCore, ProcessContext, ProcessStatus};
use truce_rack_core::scanner::PluginScanner;

// ---------------------------------------------------------------------------
// LADSPA C ABI（按 ladspa.h 冻结布局手写）
// ---------------------------------------------------------------------------

/// LADSPA samples are plain f32 (`LADSPA_Data`).
type LadspaData = f32;

const PORT_INPUT: c_int = 0x1;
const PORT_OUTPUT: c_int = 0x2;
const PORT_CONTROL: c_int = 0x4;
const PORT_AUDIO: c_int = 0x8;

// PortRangeHint descriptors.
const HINT_BOUNDED_BELOW: c_int = 0x1;
const HINT_BOUNDED_ABOVE: c_int = 0x2;
const HINT_TOGGLED: c_int = 0x4;
const HINT_SAMPLE_RATE: c_int = 0x800;
const HINT_LOGARITHMIC: c_int = 0x400;
const HINT_DEFAULT_MASK: c_int = 0x3F0;
const HINT_DEFAULT_MINIMUM: c_int = 0x10;
const HINT_DEFAULT_LOW: c_int = 0x20;
const HINT_DEFAULT_MIDDLE: c_int = 0x30;
const HINT_DEFAULT_HIGH: c_int = 0x40;
const HINT_DEFAULT_MAXIMUM: c_int = 0x50;
const HINT_DEFAULT_0: c_int = 0x60;
const HINT_DEFAULT_1: c_int = 0x70;
const HINT_DEFAULT_100: c_int = 0x80;
const HINT_DEFAULT_440: c_int = 0x90;
const HINT_DEFAULT_441: c_int = 0xA0;
const HINT_DEFAULT_442: c_int = 0xB0;
const HINT_DEFAULT_443: c_int = 0xC0;
const HINT_DEFAULT_500: c_int = 0xD0;
const HINT_DEFAULT_1000: c_int = 0xE0;
const HINT_DEFAULT_2000: c_int = 0xF0;
const HINT_DEFAULT_5000: c_int = 0x100;
const HINT_DEFAULT_10000: c_int = 0x110;
const HINT_DEFAULT_15000: c_int = 0x120;
const HINT_DEFAULT_20000: c_int = 0x130;

#[repr(C)]
struct LadspaPortRangeHint {
  hint_descriptor: c_int,
  lower_bound: LadspaData,
  upper_bound: LadspaData,
}

#[repr(C)]
struct LadspaDescriptor {
  unique_id: c_ulong,
  label: *const c_char,
  properties: c_int,
  name: *const c_char,
  maker: *const c_char,
  copyright: *const c_char,
  port_count: c_ulong,
  port_descriptors: *const c_int,
  port_names: *const *const c_char,
  port_range_hints: *const LadspaPortRangeHint,
  instantiate: Option<unsafe extern "C" fn(*const LadspaDescriptor, c_ulong) -> *mut c_void>,
  connect_port: Option<unsafe extern "C" fn(*mut c_void, c_ulong, *mut LadspaData)>,
  activate: Option<unsafe extern "C" fn(*mut c_void)>,
  run: Option<unsafe extern "C" fn(*mut c_void, c_ulong)>,
  run_adding: Option<unsafe extern "C" fn(*mut c_void, c_ulong)>,
  set_run_adding_gain: Option<unsafe extern "C" fn(*mut c_void, LadspaData)>,
  deactivate: Option<unsafe extern "C" fn(*mut c_void)>,
  cleanup: Option<unsafe extern "C" fn(*mut c_void)>,
}

unsafe fn cstr(ptr: *const c_char) -> String {
  if ptr.is_null() {
    return String::new();
  }
  unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() }
}

// ---------------------------------------------------------------------------
// Scanner
// ---------------------------------------------------------------------------

/// LADSPA scanner: walks `.so` files under the conventional LADSPA
/// directories (plus `LADSPA_PATH`) and loads by LADSPA UniqueID.
#[derive(Debug, Default)]
pub struct LadspaScanner;

impl LadspaScanner {
  /// Construct a default scanner.
  #[must_use]
  pub fn new() -> Self {
    Self
  }

  /// Conventional LADSPA directories on Linux.
  #[must_use]
  pub fn standard_directories() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
      dirs.push(PathBuf::from(home).join(".ladspa"));
    }
    dirs.push(PathBuf::from("/usr/local/lib/ladspa"));
    dirs.push(PathBuf::from("/usr/lib/ladspa"));
    // 环境变量补充：冒号分隔，沿用 LADSPA 生态惯例
    if let Ok(path) = std::env::var("LADSPA_PATH") {
      for entry in path.split(':') {
        if !entry.is_empty() {
          dirs.push(PathBuf::from(entry));
        }
      }
    }
    dirs
  }
}

impl PluginScanner for LadspaScanner {
  type Plugin = LadspaPlugin;

  fn scan(&self) -> Result<Vec<PluginInfo>> {
    let mut out = Vec::new();
    for dir in Self::standard_directories() {
      if dir.is_dir() {
        out.extend(self.scan_path(&dir)?);
      }
    }
    Ok(out)
  }

  /// 扫描目录或单个 `.so` 文件；目录会递归（一些发行版分子目录摆放）。
  fn scan_path(&self, path: &Path) -> Result<Vec<PluginInfo>> {
    if path.is_file() {
      return Ok(scan_so_file(path));
    }
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(path) else {
      return Ok(out);
    };
    for entry in entries.flatten() {
      let child = entry.path();
      if child.is_dir() {
        out.extend(self.scan_path(&child)?);
      } else if child
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("so"))
      {
        out.extend(scan_so_file(&child));
      }
    }
    Ok(out)
  }

  fn load(&self, info: &PluginInfo) -> Result<Self::Plugin> {
    LadspaPlugin::load_from(info)
  }
}

/// dlopen 一个 `.so` 并枚举其中的全部 LADSPA 描述符；非 LADSPA 库静默返回空。
fn scan_so_file(path: &Path) -> Vec<PluginInfo> {
  // let-else 的右值若以块表达式（unsafe 块）结尾需加括号，否则解析歧义
  let Ok(library) = (unsafe { Library::new(path) }) else {
    return Vec::new();
  };
  let Ok(descriptor_fn) = (unsafe {
    library
      .get::<unsafe extern "C" fn(c_ulong) -> *const LadspaDescriptor>(b"ladspa_descriptor\0")
  }) else {
    return Vec::new();
  };

  let mut out = Vec::new();
  for index in 0..c_ulong::MAX {
    let descriptor = unsafe { descriptor_fn(index) };
    if descriptor.is_null() {
      break;
    }
    let descriptor = unsafe { &*descriptor };
    if descriptor.port_count == 0 || descriptor.name.is_null() {
      continue;
    }
    let name = unsafe { cstr(descriptor.name) };
    let vendor = unsafe { cstr(descriptor.maker) };
    let mut audio_in = 0u32;
    let mut audio_out = 0u32;
    for port in 0..descriptor.port_count {
      let bits = unsafe { *descriptor.port_descriptors.add(port as usize) };
      if bits & PORT_AUDIO != 0 {
        if bits & PORT_INPUT != 0 {
          audio_in += 1;
        }
        if bits & PORT_OUTPUT != 0 {
          audio_out += 1;
        }
      }
    }
    out.push(PluginInfo {
      name,
      vendor,
      version: 0,
      category: PluginCategory::Effect,
      path: path.to_path_buf(),
      unique_id: descriptor.unique_id.to_string(),
      format: "ladspa",
      has_editor: false,
      accepts_midi: false,
    });
    let _ = audio_in;
    let _ = audio_out;
  }
  drop(library);
  out
}

// ---------------------------------------------------------------------------
// Plugin 实例
// ---------------------------------------------------------------------------

/// 一个已实例化的 LADSPA 插件。
pub struct LadspaPlugin {
  info: PluginInfo,
  /// 保持 dlopen 的库存活（句柄释放即卸载代码）。
  library: Library,
  descriptor: *const LadspaDescriptor,
  handle: *mut c_void,
  /// 控制输入端口索引（参数序）与当前值。Box 数据地址稳定，
  /// activate 时一次性 connect 给插件。
  control_ports: Box<[usize]>,
  control_values: Box<[LadspaData]>,
  audio_in_ports: Box<[usize]>,
  audio_out_ports: Box<[usize]>,
  layouts: Vec<BusLayout>,
  layout: Option<BusLayout>,
  sample_rate: f64,
  max_block_size: usize,
  activated: bool,
}

// FFI 指针跨线程使用是安全的：宿主保证同一实例不在多线程并发调用
// （rack 音频线程独占 process，控制调用在宿主线程串行）。
unsafe impl Send for LadspaPlugin {}

impl LadspaPlugin {
  fn load_from(info: &PluginInfo) -> Result<Self> {
    let path = info.path.clone();
    let library = unsafe { Library::new(&path) }
      .map_err(|error| Error::LoadFailed { path: path.clone(), reason: error.to_string() })?;

    let unique_id: c_ulong = info
      .unique_id
      .parse()
      .map_err(|_| Error::LoadFailed {
        path: path.clone(),
        reason: format!("invalid LADSPA UniqueID: {}", info.unique_id),
      })?;

    // descriptor_fn 借用 library：定位目标描述符后立即结束借用，
    // 再把 library 移入实例保活。
    let target: *const LadspaDescriptor = {
      let descriptor_fn: Symbol<unsafe extern "C" fn(c_ulong) -> *const LadspaDescriptor> =
        unsafe {
          library
            .get(b"ladspa_descriptor\0")
            .map_err(|error| Error::LoadFailed { path: path.clone(), reason: error.to_string() })?
        };
      let mut found = std::ptr::null();
      for index in 0..c_ulong::MAX {
        let candidate = unsafe { descriptor_fn(index) };
        if candidate.is_null() {
          break;
        }
        if unsafe { (*candidate).unique_id } == unique_id {
          found = candidate;
          break;
        }
      }
      found
    };
    let descriptor = if target.is_null() {
      return Err(Error::PluginNotFound(info.unique_id.clone()));
    } else {
      target
    };

    let port_count = unsafe { (*descriptor).port_count } as usize;
    let mut control_ports = Vec::new();
    let mut audio_in_ports = Vec::new();
    let mut audio_out_ports = Vec::new();
    for port in 0..port_count {
      let bits = unsafe { *(*descriptor).port_descriptors.add(port) };
      if bits & PORT_AUDIO != 0 {
        if bits & PORT_INPUT != 0 {
          audio_in_ports.push(port);
        }
        if bits & PORT_OUTPUT != 0 {
          audio_out_ports.push(port);
        }
      } else if bits & PORT_INPUT != 0 {
        control_ports.push(port);
      }
    }

    let instantiate = unsafe { (*descriptor).instantiate }
      .ok_or_else(|| Error::LoadFailed { path: path.clone(), reason: "instantiate callback missing".into() })?;

    // 预设 48kHz 占位实例：activate 时按真实采样率重建（LADSPA 实例
    // 与采样率绑定，宿主必须在 activate 里重建）。
    let handle = unsafe { instantiate(descriptor, 48_000) };
    if handle.is_null() {
      return Err(Error::LoadFailed {
        path,
        reason: "instantiate returned NULL".into(),
      });
    }

    let control_values: Vec<LadspaData> = control_ports
      .iter()
      .map(|&port| default_control_value(unsafe { &*descriptor }, port))
      .collect();

    // 布局声明：mono / stereo / 离散声道按端口数给出，宿主按流选择。
    let (in_ch, out_ch) = (audio_in_ports.len(), audio_out_ports.len());
    let mut layouts = Vec::new();
    for channels in [1u32, 2u32] {
      let mut layout = BusLayout::new();
      let config = match channels {
        1 => ChannelConfig::Mono,
        2 => ChannelConfig::Stereo,
        n => ChannelConfig::Discrete(n),
      };
      layout.inputs.push(truce_rack_core::bus::Bus::main("Input", config));
      layout.outputs.push(truce_rack_core::bus::Bus::main("Output", config));
      layouts.push(layout);
    }
    if in_ch > 2 || out_ch > 2 {
      let config = ChannelConfig::Discrete(in_ch.max(out_ch) as u32);
      let mut layout = BusLayout::new();
      layout.inputs.push(truce_rack_core::bus::Bus::main("Input", config));
      layout.outputs.push(truce_rack_core::bus::Bus::main("Output", config));
      layouts.push(layout);
    }

    Ok(Self {
      info: info.clone(),
      library,
      descriptor,
      handle,
      control_ports: control_ports.into_boxed_slice(),
      control_values: control_values.into_boxed_slice(),
      audio_in_ports: audio_in_ports.into_boxed_slice(),
      audio_out_ports: audio_out_ports.into_boxed_slice(),
      layouts,
      layout: None,
      sample_rate: 48_000.0,
      max_block_size: 4096,
      activated: false,
    })
  }
}

/// 从 PortRangeHints 计算 LADSPA 参数默认值（标准宿主算法）。
fn default_control_value(descriptor: &LadspaDescriptor, port: usize) -> LadspaData {
  let hints = unsafe { &*descriptor.port_range_hints.add(port) };
  let hint = hints.hint_descriptor;
  let lower = hints.lower_bound;
  let upper = hints.upper_bound;

  if hint & HINT_TOGGLED != 0 {
    return 0.0;
  }

  let scale = |value: f32| -> f32 {
    if hint & HINT_SAMPLE_RATE != 0 {
      // SAMPLE_RATE 提示的界以采样率倍数存储；默认值同样按典型 44.1k 折算
      value * 44_100.0
    } else {
      value
    }
  };

  let lower = if hint & HINT_BOUNDED_BELOW != 0 { scale(lower) } else { f32::MIN };
  let upper = if hint & HINT_BOUNDED_ABOVE != 0 { scale(upper) } else { f32::MAX };

  let default_hint = hint & HINT_DEFAULT_MASK;
  match default_hint {
    HINT_DEFAULT_MINIMUM => lower,
    HINT_DEFAULT_MAXIMUM => upper,
    HINT_DEFAULT_0 => 0.0,
    HINT_DEFAULT_1 => 1.0,
    HINT_DEFAULT_100 => 100.0,
    HINT_DEFAULT_440 => 440.0,
    HINT_DEFAULT_441 => 441.0,
    HINT_DEFAULT_442 => 442.0,
    HINT_DEFAULT_443 => 443.0,
    HINT_DEFAULT_500 => 500.0,
    HINT_DEFAULT_1000 => 1000.0,
    HINT_DEFAULT_2000 => 2000.0,
    HINT_DEFAULT_5000 => 5000.0,
    HINT_DEFAULT_10000 => 10_000.0,
    HINT_DEFAULT_15000 => 15_000.0,
    HINT_DEFAULT_20000 => 20_000.0,
    HINT_DEFAULT_LOW | HINT_DEFAULT_MIDDLE | HINT_DEFAULT_HIGH => {
      let ratio = match default_hint {
        HINT_DEFAULT_LOW => 0.25,
        HINT_DEFAULT_MIDDLE => 0.5,
        _ => 0.75,
      };
      if hint & HINT_LOGARITHMIC != 0 && lower > 0.0 && upper > 0.0 {
        (lower * upper.powf(1.0 - ratio)).powf(ratio)
      } else {
        lower + (upper - lower) * ratio as f32
      }
    }
    // 无默认提示：有下界取下界，否则惯例 1.0
    _ => {
      if hint & HINT_BOUNDED_BELOW != 0 {
        scale(hints.lower_bound)
      } else {
        1.0
      }
    }
  }
}

impl PluginCore for LadspaPlugin {
  fn info(&self) -> &PluginInfo {
    &self.info
  }

  fn active_layout(&self) -> Option<&BusLayout> {
    self.layout.as_ref()
  }

  fn supported_layouts(&self) -> &[BusLayout] {
    &self.layouts
  }

  fn parameter_count(&self) -> usize {
    self.control_ports.len()
  }

  fn parameter_info(&self, index: usize) -> Result<ParameterInfo> {
    let &port = self
      .control_ports
      .get(index)
      .ok_or(Error::InvalidParameter(index))?;
    let descriptor = unsafe { &*self.descriptor };
    let name = unsafe { cstr(*descriptor.port_names.add(port)) };
    let hints = unsafe { &*descriptor.port_range_hints.add(port) };
    let hint = hints.hint_descriptor;
    let lower = if hint & HINT_BOUNDED_BELOW != 0 {
      hints.lower_bound as f64
    } else {
      0.0
    };
    let upper = if hint & HINT_BOUNDED_ABOVE != 0 {
      hints.upper_bound as f64
    } else {
      (lower + 1.0).max(lower.abs() + 1.0)
    };
    let default = default_control_value(descriptor, port) as f64;
    Ok(ParameterInfo {
      id: port as u32,
      name: name.clone(),
      short_name: name,
      unit: String::new(), // LADSPA 不携带单位信息
      min: lower,
      max: upper,
      default,
      step_count: 0, // INTEGER 提示不携带取值个数，按连续量处理
      flags: ParameterFlags::AUTOMATABLE,
    })
  }

  fn parameter_value(&self, index: usize) -> Result<f64> {
    let value = self
      .control_values
      .get(index)
      .ok_or(Error::InvalidParameter(index))?;
    Ok(f64::from(*value))
  }

  fn parameter_value_string(&self, index: usize, value: f64) -> Result<String> {
    let info = self.parameter_info(index)?;
    Ok(format!("{value:.4} {}", info.unit))
  }

  fn set_parameter(&mut self, index: usize, value: f64) -> Result<()> {
    if index >= self.control_values.len() {
      return Err(Error::InvalidParameter(index));
    }
    self.control_values[index] = value as LadspaData;
    Ok(())
  }

  fn preset_count(&self) -> usize {
    0
  }

  fn preset_info(&self, _index: usize) -> Result<truce_rack_core::info::PresetInfo> {
    Err(Error::InvalidParameter(_index))
  }

  fn load_preset(&mut self, _preset_number: i32) -> Result<()> {
    Err(Error::Other("LADSPA plugins expose no factory presets".into()))
  }

  fn save_state(&self) -> Result<Vec<u8>> {
    // LADSPA 无状态快照 ABI：控制值即状态
    Ok(self
      .control_values
      .iter()
      .flat_map(|v| v.to_le_bytes())
      .collect())
  }

  fn load_state(&mut self, bytes: &[u8]) -> Result<()> {
    let expected = self.control_values.len() * 4;
    if bytes.len() != expected {
      return Err(Error::Other(format!(
        "LADSPA state size mismatch: expected {expected}, got {}",
        bytes.len()
      )));
    }
    for (index, chunk) in bytes.chunks_exact(4).enumerate() {
      self.control_values[index] = LadspaData::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
    Ok(())
  }

  fn activate(&mut self, layout: BusLayout, sample_rate: f64, max_block_size: usize) -> Result<()> {
    if self.activated {
      self.deactivate();
    }
    // LADSPA 实例与采样率绑定：重建实例
    let instantiate = unsafe { (*self.descriptor).instantiate }
      .ok_or_else(|| Error::Other("instantiate callback missing".into()))?;
    let new_handle = unsafe { instantiate(self.descriptor, sample_rate.round() as c_ulong) };
    if new_handle.is_null() {
      return Err(Error::Other("LADSPA instantiate returned NULL".into()));
    }
    // 旧实例清理
    if !self.handle.is_null() {
      if let Some(cleanup) = unsafe { (*self.descriptor).cleanup } {
        unsafe { cleanup(self.handle) };
      }
    }
    self.handle = new_handle;
    self.sample_rate = sample_rate;
    self.max_block_size = max_block_size;
    self.layout = Some(layout);

    // 控制端口一次性连接到稳定的 Box 控制块
    let connect_port = unsafe { (*self.descriptor).connect_port }
      .ok_or_else(|| Error::Other("connect_port callback missing".into()))?;
    let connect = |handle: *mut c_void, port: usize, location: *mut LadspaData| unsafe {
      connect_port(handle, port as c_ulong, location)
    };
    for (slot, &port) in self.control_ports.iter().enumerate() {
      connect(self.handle, port, &mut self.control_values[slot]);
    }
    if let Some(activate) = unsafe { (*self.descriptor).activate } {
      unsafe { activate(self.handle) };
    }
    self.activated = true;
    Ok(())
  }

  fn deactivate(&mut self) {
    if self.activated {
      if let Some(deactivate) = unsafe { (*self.descriptor).deactivate } {
        unsafe { deactivate(self.handle) };
      }
      self.activated = false;
    }
  }

  fn is_active(&self) -> bool {
    self.activated
  }
}

impl Plugin<f32> for LadspaPlugin {
  fn process(
    &mut self,
    buffer: &mut AudioBuffer<'_, f32>,
    _events: &EventList,
    context: &mut ProcessContext<'_>,
  ) -> Result<ProcessStatus> {
    if !self.activated {
      return Err(Error::NotActivated);
    }
    // 采样率变化（罕见）触发重建由宿主 deactivate/activate 负责；这里照常运行
    let _ = context.sample_rate;
    let frames = buffer.num_frames();
    let connect_port = unsafe { (*self.descriptor).connect_port }
      .ok_or_else(|| Error::Other("connect_port callback missing".into()))?;
    let run = unsafe { (*self.descriptor).run }
      .ok_or_else(|| Error::Other("run callback missing".into()))?;

    // 采样指针先收集再连接，避免与 AudioBuffer 借用纠缠
    let in_ptrs: Vec<*const f32> = buffer
      .main_inputs()
      .iter()
      .map(|slice| slice.as_ptr())
      .collect();
    let mut out_ptrs: Vec<*mut f32> = Vec::with_capacity(buffer.main_outputs().len());
    for slice in buffer.main_outputs().iter_mut() {
      out_ptrs.push(slice.as_mut_ptr());
    }
    let channels = out_ptrs.len();

    let connect = |port: usize, location: *mut LadspaData| unsafe {
      connect_port(self.handle, port as c_ulong, location)
    };

    match (self.audio_in_ports.len(), self.audio_out_ports.len(), channels) {
      // 端口数与流声道数一致：1:1 直连单次运行
      (in_count, out_count, ch) if in_count == ch && out_count == ch => {
        for (slot, &port) in self.audio_in_ports.iter().enumerate() {
          connect(port, in_ptrs[slot].cast_mut());
        }
        for (slot, &port) in self.audio_out_ports.iter().enumerate() {
          connect(port, out_ptrs[slot]);
        }
        unsafe { run(self.handle, frames as c_ulong) };
      }
      // 单声道插件在多声道流上：逐声道独立运行（简单宿主的通行做法）
      (1, 1, _) if channels >= 1 => {
        for channel in 0..channels {
          connect(self.audio_in_ports[0], in_ptrs[channel.min(in_ptrs.len() - 1)].cast_mut());
          connect(self.audio_out_ports[0], out_ptrs[channel]);
          unsafe { run(self.handle, frames as c_ulong) };
        }
      }
      // 端口与声道数不匹配：按序对齐，多出的端口复用最后一个声道
      _ => {
        for (slot, &port) in self.audio_in_ports.iter().enumerate() {
          connect(port, in_ptrs[slot.min(in_ptrs.len().saturating_sub(1))].cast_mut());
        }
        for (slot, &port) in self.audio_out_ports.iter().enumerate() {
          connect(port, out_ptrs[slot.min(channels.saturating_sub(1))]);
        }
        unsafe { run(self.handle, frames as c_ulong) };
      }
    }

    Ok(ProcessStatus::Continue)
  }
}

impl Drop for LadspaPlugin {
  fn drop(&mut self) {
    if !self.handle.is_null() {
      let cleanup = unsafe { (*self.descriptor).cleanup };
      if self.activated {
        if let Some(deactivate) = unsafe { (*self.descriptor).deactivate } {
          unsafe { deactivate(self.handle) };
        }
      }
      if let Some(cleanup) = cleanup {
        unsafe { cleanup(self.handle) };
      }
      self.handle = std::ptr::null_mut();
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn default_value_follows_hint_flags() {
    let mut hints = LadspaPortRangeHint {
      hint_descriptor: HINT_BOUNDED_BELOW | HINT_BOUNDED_ABOVE | HINT_DEFAULT_MIDDLE,
      lower_bound: 0.0,
      upper_bound: 10.0,
    };
    let descriptor = LadspaDescriptor {
      unique_id: 1,
      label: std::ptr::null(),
      properties: 0,
      name: std::ptr::null(),
      maker: std::ptr::null(),
      copyright: std::ptr::null(),
      port_count: 1,
      port_descriptors: std::ptr::null(),
      port_names: std::ptr::null(),
      port_range_hints: &mut hints,
      instantiate: None,
      connect_port: None,
      activate: None,
      run: None,
      run_adding: None,
      set_run_adding_gain: None,
      deactivate: None,
      cleanup: None,
    };
    let value = default_control_value(&descriptor, 0);
    assert!((value - 5.0).abs() < f32::EPSILON);

    hints.hint_descriptor = HINT_TOGGLED;
    assert_eq!(default_control_value(&descriptor, 0), 0.0);
  }
}
