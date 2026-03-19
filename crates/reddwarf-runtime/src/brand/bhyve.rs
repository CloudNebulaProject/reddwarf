use crate::error::Result;
use crate::types::ZoneConfig;

/// Get the install arguments for a bhyve brand zone
///
/// Bhyve zones use hardware virtualization. If a disk image is specified,
/// it is passed as a boot disk device.
pub fn bhyve_install_args(config: &ZoneConfig) -> Result<Vec<String>> {
    // bhyve brand zones typically install without extra arguments.
    // If a disk image is provided, it can be used as the boot disk.
    if let Some(ref _disk_image) = config.bhyve_disk_image {
        // The disk device is configured in zonecfg, not install args.
        // Standard install is sufficient.
        Ok(vec![])
    } else {
        Ok(vec![])
    }
}

/// Generate bhyve-specific zonecfg lines for device passthrough
pub fn bhyve_zonecfg_lines(config: &ZoneConfig) -> Vec<String> {
    let mut lines = Vec::new();

    // Add disk device if specified (typically a ZFS zvol)
    if let Some(ref disk_image) = config.bhyve_disk_image {
        lines.push("add device".to_string());
        lines.push(format!("set match={}", disk_image));
        lines.push("end".to_string());
    }

    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::*;

    fn make_bhyve_config(disk_image: Option<String>) -> ZoneConfig {
        ZoneConfig {
            zone_name: "bhyve-test".to_string(),
            brand: ZoneBrand::Bhyve,
            zonepath: "/zones/bhyve-test".to_string(),
            network: NetworkMode::Etherstub(EtherstubConfig {
                etherstub_name: "stub0".to_string(),
                vnic_name: "vnic0".to_string(),
                ip_address: "10.0.0.2".to_string(),
                gateway: "10.0.0.1".to_string(),
                prefix_len: 16,
            }),
            storage: ZoneStorageOpts::default(),
            lx_image_path: None,
            bhyve_disk_image: disk_image,
            processes: vec![],
            cpu_cap: None,
            memory_cap: None,
            fs_mounts: vec![],
        }
    }

    #[test]
    fn test_bhyve_install_args_no_disk() {
        let config = make_bhyve_config(None);
        let args = bhyve_install_args(&config).unwrap();
        assert!(args.is_empty());
    }

    #[test]
    fn test_bhyve_install_args_with_disk() {
        let config = make_bhyve_config(Some("/dev/zvol/rpool/bhyve-disk".to_string()));
        let args = bhyve_install_args(&config).unwrap();
        assert!(args.is_empty()); // disk is in zonecfg, not install args
    }

    #[test]
    fn test_bhyve_zonecfg_lines_no_disk() {
        let config = make_bhyve_config(None);
        let lines = bhyve_zonecfg_lines(&config);
        assert!(lines.is_empty());
    }

    #[test]
    fn test_bhyve_zonecfg_lines_with_disk() {
        let config = make_bhyve_config(Some("/dev/zvol/rpool/bhyve-disk".to_string()));
        let lines = bhyve_zonecfg_lines(&config);
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("add device"));
        assert!(lines[1].contains("/dev/zvol/rpool/bhyve-disk"));
        assert!(lines[2].contains("end"));
    }
}
