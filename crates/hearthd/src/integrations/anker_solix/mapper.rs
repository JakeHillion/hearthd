//! Native measurements mapped to Matter units: battery percentage in half-points,
//! temperature in hundredths Celsius, and power in milliwatts, with imports
//! positive and outputs negative relative to the station. No energy counters
//! or battery-power estimates are derived from the reported load/input watts.
//!
//! The station is modelled from the parts Matter's Battery Storage device type
//! is built from, without claiming that type: the specification excludes UPSes
//! and portable batteries from it. The battery and both inputs are power
//! sources, each port that reports power is an Electrical Sensor, and the
//! usage mode decides which source the station draws on first.

use std::collections::HashMap;

use super::protocol::Snapshot;
use crate::matter::*;

pub const BATTERY: u16 = 1;
pub const AC_OUTPUT: u16 = 2;
pub const GRID_INPUT: u16 = 3;
pub const DC_INPUT: u16 = 4;
pub const USB: u16 = 5;
pub const TEMPERATURE: u16 = 6;
pub const SETTINGS: u16 = 7;

const STANDARD_MODE: u8 = 0;
const SELF_CONSUMPTION_MODE: u8 = 2;

fn power(watts: Option<u16>, mode: PowerMode, output: bool) -> Cluster {
    Cluster::ElectricalPowerMeasurement(ElectricalPowerMeasurementCluster {
        power_mode: mode,
        active_power: watts.map(|value| i64::from(value) * if output { -1000 } else { 1000 }),
        ..Default::default()
    })
}

fn topology(topology: PowerTopology) -> Cluster {
    Cluster::PowerTopology(PowerTopologyCluster { topology })
}

fn tags(tags: impl IntoIterator<Item = Tag>) -> Vec<SemanticTag> {
    tags.into_iter().map(SemanticTag::from).collect()
}

fn labelled(tag: Tag, label: &str) -> SemanticTag {
    SemanticTag {
        tag,
        label: Some(label.into()),
    }
}

fn input(
    description: &str,
    current: WiredCurrentType,
    order: Option<u8>,
    watts: Option<u16>,
    mode: PowerMode,
) -> Endpoint {
    Endpoint::from_clusters([
        Cluster::PowerSource(PowerSourceCluster {
            features: PowerSourceFeatures {
                wired: true,
                ..Default::default()
            },
            status: match watts {
                Some(1..) => PowerSourceStatus::Active,
                _ => PowerSourceStatus::Unspecified,
            },
            order,
            description: description.into(),
            wired_current_type: Some(current),
            ..Default::default()
        }),
        power(watts, mode, false),
        topology(PowerTopology::Node),
    ])
    .with_device_types([DeviceType::PowerSource, DeviceType::ElectricalSensor])
}

pub fn node(serial: &str, name: &str, snapshot: &Snapshot) -> Node {
    // Standard mode passes the grid through and holds the battery back;
    // self-consumption discharges the battery first, down to the reserve.
    let (grid_order, battery_order) = match snapshot.mode {
        Some(STANDARD_MODE) => (Some(0), Some(1)),
        Some(SELF_CONSUMPTION_MODE) => (Some(1), Some(0)),
        _ => (None, None),
    };
    let battery = Endpoint::from_clusters([Cluster::PowerSource(PowerSourceCluster {
        features: PowerSourceFeatures {
            battery: true,
            rechargeable: true,
            ..Default::default()
        },
        status: match snapshot.flow {
            Some(1) => PowerSourceStatus::Active,
            Some(0 | 2) => PowerSourceStatus::Standby,
            _ => PowerSourceStatus::Unspecified,
        },
        order: battery_order,
        description: "S2000 battery".into(),
        bat_percent_remaining: snapshot.soc.map(|value| value * 2),
        bat_charge_state: snapshot.flow.map(|flow| match flow {
            2 => BatChargeState::IsCharging,
            0 | 1 => BatChargeState::IsNotCharging,
            _ => BatChargeState::Unknown,
        }),
        bat_time_remaining: (snapshot.flow == Some(1))
            .then_some(snapshot.remaining_seconds)
            .flatten(),
        bat_time_to_full_charge: (snapshot.flow == Some(2))
            .then_some(snapshot.remaining_seconds)
            .flatten(),
        ..Default::default()
    })])
    .with_device_types([DeviceType::PowerSource])
    .with_tags(tags([Tag::PowerSource(PowerSourceTag::Battery)]));
    let mut ac = vec![
        power(snapshot.ac_watts, PowerMode::Ac, true),
        topology(PowerTopology::Tree),
    ];
    let mut ac_types = vec![DeviceType::ElectricalSensor];
    if let Some(on_off) = snapshot.ac_on {
        ac.push(Cluster::OnOff(OnOffCluster { on_off }));
        ac_types.insert(0, DeviceType::OnOffPlugInUnit);
    }
    let settings = Endpoint::from_clusters([
        Cluster::ModeSelect(ModeSelectCluster {
            description: "S2000 native usage mode".into(),
            supported_modes: vec![
                ModeOption {
                    label: "Standard".into(),
                    mode: STANDARD_MODE,
                },
                ModeOption {
                    label: "Self-consumption".into(),
                    mode: SELF_CONSUMPTION_MODE,
                },
            ],
            current_mode: snapshot
                .mode
                .filter(|mode| [STANDARD_MODE, SELF_CONSUMPTION_MODE].contains(mode)),
        }),
        Cluster::BatteryStorageControl(BatteryStorageControlCluster {
            charge_power_limit: snapshot
                .charge_cap_watts
                .map(|value| i64::from(value) * 1000),
            max_charge_power_limit: snapshot
                .max_charge_cap_watts
                .map(|value| i64::from(value) * 1000),
            charge_limit: snapshot.max_soc,
            reserve: snapshot.backup_soc,
        }),
    ])
    .with_device_types([DeviceType::ModeSelect]);
    Node {
        key: LocalKey::from(serial),
        name: Some(name.into()),
        endpoints: HashMap::from([
            (BATTERY, battery),
            (
                AC_OUTPUT,
                Endpoint::from_clusters(ac)
                    .with_device_types(ac_types)
                    .with_tags([labelled(
                        Tag::ElectricalMeasurement(ElectricalMeasurementTag::Ac),
                        "AC output",
                    )]),
            ),
            (
                GRID_INPUT,
                input(
                    "Grid input",
                    WiredCurrentType::Ac,
                    grid_order,
                    snapshot.grid_watts,
                    PowerMode::Ac,
                )
                .with_tags(tags([
                    Tag::PowerSource(PowerSourceTag::Grid),
                    Tag::ElectricalMeasurement(ElectricalMeasurementTag::Ac),
                ])),
            ),
            (
                DC_INPUT,
                // Solar or a car socket: the station cannot tell which.
                input(
                    "DC input",
                    WiredCurrentType::Dc,
                    None,
                    snapshot.dc_watts,
                    PowerMode::Dc,
                )
                .with_tags(tags([
                    Tag::PowerSource(PowerSourceTag::Unknown),
                    Tag::ElectricalMeasurement(ElectricalMeasurementTag::Dc),
                ])),
            ),
            (
                USB,
                Endpoint::from_clusters([
                    power(snapshot.usb_watts, PowerMode::Dc, true),
                    topology(PowerTopology::Tree),
                ])
                .with_device_types([DeviceType::ElectricalSensor])
                .with_tags([labelled(
                    Tag::ElectricalMeasurement(ElectricalMeasurementTag::Dc),
                    "USB",
                )]),
            ),
            (
                TEMPERATURE,
                Endpoint::from_clusters([Cluster::TemperatureMeasurement(
                    TemperatureMeasurementCluster {
                        measured_value: snapshot.temperature.map(|value| i16::from(value) * 100),
                    },
                )])
                .with_device_types([DeviceType::TemperatureSensor]),
            ),
            (SETTINGS, settings),
        ]),
    }
}

#[cfg(test)]
mod tests {
    use super::super::protocol::tests::*;
    use super::*;

    fn cluster(node: &Node, endpoint: u16, id: ClusterId) -> &Cluster {
        &node.endpoints[&endpoint].clusters[id.name()]
    }

    fn source(node: &Node, endpoint: u16) -> &PowerSourceCluster {
        let Cluster::PowerSource(source) = cluster(node, endpoint, ClusterId::PowerSource) else {
            panic!()
        };
        source
    }

    #[test]
    fn matter_units_signs_types_and_unknown_measurements_are_preserved() {
        let snapshot = Snapshot::decode(&telemetry()).unwrap();
        let node = node(SERIAL, "Rack", &snapshot);
        assert_eq!(node.key.as_str(), SERIAL);
        for endpoint in node.endpoints.values() {
            assert!(endpoint.missing_mandatory_clusters().is_empty());
        }
        let battery = source(&node, BATTERY);
        assert_eq!(battery.bat_percent_remaining, Some(146));
        assert_eq!(battery.bat_time_to_full_charge, Some(5400));
        assert_eq!(battery.bat_time_remaining, None);
        assert_eq!(battery.bat_charge_state, Some(BatChargeState::IsCharging));
        let Cluster::TemperatureMeasurement(temperature) =
            cluster(&node, TEMPERATURE, ClusterId::TemperatureMeasurement)
        else {
            panic!()
        };
        assert_eq!(temperature.measured_value, Some(2600));
        for (endpoint, expected) in [(GRID_INPUT, 1_343_000), (AC_OUTPUT, -224_000), (USB, -7000)] {
            let Cluster::ElectricalPowerMeasurement(power) =
                cluster(&node, endpoint, ClusterId::ElectricalPowerMeasurement)
            else {
                panic!()
            };
            assert_eq!(power.active_power, Some(expected));
            assert_eq!(
                (power.voltage, power.active_current, power.frequency),
                (None, None, None)
            );
        }
        let Cluster::BatteryStorageControl(storage) =
            cluster(&node, SETTINGS, ClusterId::BatteryStorageControl)
        else {
            panic!()
        };
        assert_eq!(
            storage,
            &BatteryStorageControlCluster {
                charge_power_limit: Some(800_000),
                max_charge_power_limit: Some(1_100_000),
                charge_limit: Some(95),
                reserve: Some(10),
            }
        );
        let mut full = snapshot;
        full.soc = Some(100);
        full.flow = Some(0);
        let node = super::node(SERIAL, "Rack", &full);
        let battery = source(&node, BATTERY);
        assert_eq!(
            battery.bat_charge_state,
            Some(BatChargeState::IsNotCharging)
        );
        assert_eq!(battery.bat_percent_remaining, Some(200));
    }

    #[test]
    fn endpoints_are_told_apart_by_their_tags() {
        let node = node(SERIAL, "Rack", &Snapshot::decode(&telemetry()).unwrap());
        assert_eq!(node.ambiguous_endpoints(), []);
        assert_eq!(
            node.endpoints[&GRID_INPUT].tags,
            tags([
                Tag::PowerSource(PowerSourceTag::Grid),
                Tag::ElectricalMeasurement(ElectricalMeasurementTag::Ac),
            ])
        );
        assert_eq!(
            node.endpoints[&BATTERY].tags,
            tags([Tag::PowerSource(PowerSourceTag::Battery)])
        );
    }

    #[test]
    fn sources_declare_their_kind_and_sensors_their_scope() {
        let node = node(SERIAL, "Rack", &Snapshot::decode(&telemetry()).unwrap());
        let battery = source(&node, BATTERY).features;
        assert!(battery.battery && battery.rechargeable && !battery.wired);
        for (endpoint, current) in [
            (GRID_INPUT, WiredCurrentType::Ac),
            (DC_INPUT, WiredCurrentType::Dc),
        ] {
            let input = source(&node, endpoint);
            assert!(input.features.wired && !input.features.battery);
            assert_eq!(input.wired_current_type, Some(current));
        }
        for (endpoint, expected) in [
            (GRID_INPUT, PowerTopology::Node),
            (DC_INPUT, PowerTopology::Node),
            (AC_OUTPUT, PowerTopology::Tree),
            (USB, PowerTopology::Tree),
        ] {
            assert_eq!(
                cluster(&node, endpoint, ClusterId::PowerTopology),
                &Cluster::PowerTopology(PowerTopologyCluster { topology: expected })
            );
        }
    }

    #[test]
    fn the_usage_mode_decides_which_source_comes_first() {
        let mut snapshot = Snapshot::decode(&telemetry()).unwrap();
        for (mode, grid, battery) in [
            (Some(0), Some(0), Some(1)),
            (Some(2), Some(1), Some(0)),
            (Some(1), None, None),
            (None, None, None),
        ] {
            snapshot.mode = mode;
            let node = node(SERIAL, "Rack", &snapshot);
            assert_eq!(
                (
                    source(&node, GRID_INPUT).order,
                    source(&node, BATTERY).order
                ),
                (grid, battery),
                "mode {mode:?}"
            );
            assert_eq!(source(&node, DC_INPUT).order, None);
        }
    }

    #[test]
    fn status_says_which_sources_are_supplying_power() {
        let mut snapshot = Snapshot::decode(&telemetry()).unwrap();
        for (flow, grid, battery) in [
            (Some(1), Some(0), PowerSourceStatus::Active),
            (Some(0), Some(290), PowerSourceStatus::Standby),
            (Some(2), Some(1343), PowerSourceStatus::Standby),
            (None, None, PowerSourceStatus::Unspecified),
        ] {
            snapshot.flow = flow;
            snapshot.grid_watts = grid;
            snapshot.dc_watts = Some(0);
            let node = node(SERIAL, "Rack", &snapshot);
            assert_eq!(source(&node, BATTERY).status, battery, "flow {flow:?}");
            let expected = if grid.is_some_and(|watts| watts > 0) {
                PowerSourceStatus::Active
            } else {
                PowerSourceStatus::Unspecified
            };
            assert_eq!(source(&node, GRID_INPUT).status, expected, "grid {grid:?}");
            assert_eq!(
                source(&node, DC_INPUT).status,
                PowerSourceStatus::Unspecified
            );
        }
    }
}
