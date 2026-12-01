use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{Device, DeviceId, SupportedStreamConfig};
use serde::Serialize;

use crate::AudioError;

#[derive(Debug, Serialize)]
pub struct AudioDevices {
    pub host: String,
    pub inputs: Vec<AudioDevice>,
    pub outputs: Vec<AudioDevice>,
}

#[derive(Debug, Serialize)]
pub struct AudioDevice {
    pub id: Option<String>,
    pub name: Option<String>,
    pub is_default: bool,
    pub default_format: Option<DeviceFormat>,
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DeviceFormat {
    pub channels: u16,
    pub sample_rate_hz: u32,
    pub sample_format: String,
}

impl From<&SupportedStreamConfig> for DeviceFormat {
    fn from(config: &SupportedStreamConfig) -> Self {
        Self {
            channels: config.channels(),
            sample_rate_hz: config.sample_rate(),
            sample_format: format!("{:?}", config.sample_format()),
        }
    }
}

/// Enumerate endpoints and default mix formats without opening audio streams.
pub fn probe_devices() -> Result<AudioDevices, AudioError> {
    let host = cpal::default_host();
    let default_input = host
        .default_input_device()
        .and_then(|device| device.id().ok());
    let default_output = host
        .default_output_device()
        .and_then(|device| device.id().ok());
    let inputs = host
        .input_devices()
        .map_err(|error| AudioError::backend("enumerating microphones", error))?
        .map(|device| describe(device, default_input.as_ref(), Device::default_input_config))
        .collect();
    let outputs = host
        .output_devices()
        .map_err(|error| AudioError::backend("enumerating speakers", error))?
        .map(|device| {
            describe(
                device,
                default_output.as_ref(),
                Device::default_output_config,
            )
        })
        .collect();
    Ok(AudioDevices {
        host: host.id().name().to_owned(),
        inputs,
        outputs,
    })
}

pub(crate) fn device_by_id(
    raw_id: &str,
    side: &'static str,
    supports_side: impl FnOnce(&Device) -> bool,
) -> Result<Device, AudioError> {
    let id = raw_id
        .parse::<DeviceId>()
        .map_err(|source| AudioError::InvalidDeviceId {
            side,
            id: raw_id.to_owned(),
            source,
        })?;
    let host = cpal::host_from_id(id.host())
        .map_err(|error| AudioError::backend("opening audio device host", error))?;
    host.device_by_id(&id)
        .filter(supports_side)
        .ok_or_else(|| AudioError::UnknownDeviceId {
            side,
            id: raw_id.to_owned(),
        })
}

fn describe(
    device: Device,
    default: Option<&DeviceId>,
    default_config: impl FnOnce(&Device) -> Result<SupportedStreamConfig, cpal::Error>,
) -> AudioDevice {
    let mut errors = Vec::new();
    let id = device.id();
    let is_default = id.as_ref().is_ok_and(|id| Some(id) == default);
    let name = device.description().map(|info| info.name().to_owned());
    let format = default_config(&device).map(|config| DeviceFormat::from(&config));
    AudioDevice {
        id: note_device_error(id.map(|id| id.to_string()), "id", &mut errors),
        name: note_device_error(name, "description", &mut errors),
        is_default,
        default_format: note_device_error(format, "default format", &mut errors),
        errors,
    }
}

fn note_device_error<T>(
    result: Result<T, cpal::Error>,
    field: &str,
    errors: &mut Vec<String>,
) -> Option<T> {
    result
        .map_err(|error| errors.push(format!("{field}: {error}")))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_selection_requires_a_full_cpal_id() {
        assert!(matches!(
            device_by_id("friendly name", "input", Device::supports_input),
            Err(AudioError::InvalidDeviceId { side: "input", .. })
        ));
    }
}
