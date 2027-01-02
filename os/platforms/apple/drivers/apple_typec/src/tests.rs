use crate::*;
use std::{collections::BTreeMap, vec, vec::Vec};

const MODE: u8 = 0x03;
const STATUS: u8 = 0x1a;
const POWER: u8 = 0x3f;
const DP: u8 = 0x58;
const TBT: u8 = 0x59;
const DATA: u8 = 0x5f;
const ORDER: [u8; 8] = [MODE, STATUS, DATA, POWER, DP, TBT, DATA, STATUS];

// Status fields.
const PLUG: u32 = 1;
const PARTNER: u32 = 6 << 1;
const FLIPPED: u32 = 1 << 4;
const SOURCE: u32 = 1 << 5;
const DFP: u32 = 1 << 6;
const HOST: u32 = PLUG | PARTNER | SOURCE | DFP;

// Data status fields.
const LINK: u32 = 1;
const LINK_FLIPPED: u32 = 1 << 1;
const USB2: u32 = 1 << 4;
const USB3: u32 = 1 << 5;
const GEN2: u32 = 1 << 6;
const UFP: u32 = 1 << 7;
const DP_ON: u32 = 1 << 8;
const DP_SINK: u32 = 1 << 9;
const TBT_ON: u32 = 1 << 16;

const fn pins(group: u32) -> u32 {
    group << 10
}

/// Register contents, a log of the reads, and a scripted event before the n-th read.
struct Mock {
    bus: Bus,
    registers: BTreeMap<u8, Vec<u8>>,
    reads: Vec<u8>,
    before_read: Option<(usize, Event)>,
}

#[derive(Clone, Copy)]
enum Event {
    Fail(TransportError),
    Unplug,
    Set(u8, u32),
}

impl Mock {
    fn new(status: u32, power: u16, dp: u8, tbt: u8, data: u32) -> Self {
        let mut dp_bytes = vec![0; 17];
        dp_bytes[0] = dp;
        let mut tbt_bytes = vec![0; 13];
        tbt_bytes[0] = tbt;
        let registers = BTreeMap::from([
            (MODE, b"APP ".to_vec()),
            (STATUS, status.to_le_bytes().to_vec()),
            (POWER, power.to_le_bytes().to_vec()),
            (DP, dp_bytes),
            (TBT, tbt_bytes),
            (DATA, data.to_le_bytes().to_vec()),
        ]);
        Self { bus: Bus::Spmi, registers, reads: Vec::new(), before_read: None }
    }

    /// A partner on a port that is power source and USB host.
    fn host(data: u32) -> Self {
        let flipped = if data & LINK_FLIPPED != 0 { FLIPPED } else { 0 };
        let dp = if data & DP_ON != 0 { 3 } else { 0 };
        let tbt = if data & TBT_ON != 0 { 3 } else { 0 };
        Self::new(HOST | flipped, 1, dp, tbt, data)
    }

    fn with(mut self, register: u8, bytes: &[u8]) -> Self {
        self.registers.insert(register, bytes.to_vec());
        self
    }

    fn before(mut self, read: usize, event: Event) -> Self {
        self.before_read = Some((read, event));
        self
    }

    fn fetch(&mut self, register: u8) -> Result<Vec<u8>, TransportError> {
        if let Some((read, event)) = self.before_read {
            if read == self.reads.len() {
                match event {
                    Event::Fail(error) => return Err(error),
                    Event::Unplug => {
                        for (register, bytes) in &mut self.registers {
                            if *register != MODE {
                                bytes.fill(0);
                            }
                        }
                    }
                    Event::Set(register, value) => {
                        self.registers.insert(register, value.to_le_bytes().to_vec());
                    }
                }
            }
        }
        self.reads.push(register);
        Ok(self.registers[&register].clone())
    }
}

impl PortTransport for &mut Mock {
    fn bus(&self) -> Bus {
        self.bus
    }

    fn read_register(&mut self, register: u8, out: &mut [u8]) -> Result<usize, TransportError> {
        let bytes = self.fetch(register)?;
        let valid = bytes.len().min(out.len());
        out[..valid].copy_from_slice(&bytes[..valid]);
        Ok(bytes.len())
    }
}

/// The same contents behind the I2C byte-count framing.
impl I2cReadBus for &mut Mock {
    fn read_from(&mut self, register: u8, out: &mut [u8]) -> Result<(), TransportError> {
        let bytes = self.fetch(register)?;
        let reply = [&[bytes.len() as u8], &bytes[..]].concat();
        out.fill(0xff);
        let valid = reply.len().min(out.len());
        out[..valid].copy_from_slice(&reply[..valid]);
        Ok(())
    }
}

/// Observe over both buses and require the same answer.
fn observe(mut mock: Mock) -> Observation {
    let registers = mock.registers.clone();
    let spmi = PortObserver::new(0x8132, &mut mock).ok().unwrap().observe();
    assert!(ORDER.starts_with(&mock.reads), "{:x?}", mock.reads);
    mock.registers = registers;
    mock.reads.clear();
    let i2c = PortObserver::new(0x8103, I2cTransport::new(&mut mock)).ok().unwrap().observe();
    assert_eq!(spmi, i2c);
    assert_eq!(spmi.evidence, Evidence::Provisional);
    if spmi.fault.is_some() {
        assert_eq!(spmi.state, PortState::Disconnected);
    }
    spmi
}

#[track_caller]
fn assert_state(mock: Mock, state: PortState) {
    let seen = observe(mock);
    assert_eq!((seen.state, seen.fault), (state, None));
}

#[track_caller]
fn assert_fault(mock: Mock, fault: Fault) {
    assert_eq!(observe(mock).fault, Some(fault));
}

#[track_caller]
fn assert_contradiction(mock: Mock, contradiction: Contradiction) {
    let seen = observe(mock);
    assert_eq!(seen.fault, Some(Fault::Contradiction(contradiction)));
    assert!(seen.registers.is_some());
}

#[test]
fn display_port_pin_assignments_in_both_orientations() {
    let cases = [
        (pins(1), PinAssignment::C, 4),
        (pins(1) | USB3, PinAssignment::D, 2),
        (pins(0), PinAssignment::E, 4),
    ];
    for (bits, pin_assignment, lanes) in cases {
        assert_eq!(pin_assignment.display_port_lanes(), lanes);
        for (flip, orientation) in [(0, Orientation::Normal), (LINK_FLIPPED, Orientation::Flipped)] {
            for (sink, role) in [(0, DpRole::Source), (DP_SINK, DpRole::Sink)] {
                let mock = Mock::host(LINK | DP_ON | USB2 | bits | flip | sink);
                assert_state(mock, PortState::DisplayPort { pin_assignment, orientation, role });
            }
        }
    }
}

#[test]
fn obsolete_and_invalid_pin_assignments_are_not_active() {
    for bits in [USB3, pins(2), pins(2) | USB3, pins(2) | DP_SINK] {
        let state = PortState::Unknown(UnknownReason::UnsupportedPinAssignment);
        assert_state(Mock::host(LINK | DP_ON | bits), state);
    }
    for bits in [USB3 | DP_SINK, pins(3), pins(3) | USB3] {
        assert_contradiction(Mock::host(LINK | DP_ON | bits), Contradiction::InvalidPinAssignment);
    }
}

#[test]
fn usb_and_thunderbolt() {
    for (flip, orientation) in [(0, Orientation::Normal), (LINK_FLIPPED, Orientation::Flipped)] {
        assert_state(Mock::host(LINK | USB2 | flip), PortState::Usb2);
        assert_state(Mock::host(LINK | USB2 | USB3 | flip), PortState::Usb3 { orientation, gen2: false });
        assert_state(Mock::host(LINK | USB3 | GEN2 | flip), PortState::Usb3 { orientation, gen2: true });
        let cable = 3 << 25 | 1 << 28;
        assert_state(
            Mock::host(LINK | TBT_ON | cable | flip),
            PortState::Thunderbolt {
                orientation,
                cable_speed: Some(CableSpeed::Gbps10And20),
                cable_generation: Some(CableGeneration::Fourth),
            },
        );
    }
    assert_state(
        Mock::host(LINK | TBT_ON | 7 << 25 | 2 << 28),
        PortState::Thunderbolt { orientation: Orientation::Normal, cable_speed: None, cable_generation: None },
    );
    // Power sink and USB device, with a powered cable and a PD contract.
    let device = Mock::new(PLUG | 7 << 1 | 2 << 20, 0b1111, 0, 0, LINK | USB2 | UFP);
    let seen = observe(device);
    assert_eq!(seen.state, PortState::Usb2);
    let registers = seen.registers.unwrap();
    assert_eq!(registers.status.connection(), Connection::PartnerWithPoweredCable);
    assert_eq!(registers.status.vbus(), Vbus::Negotiated);
    assert_eq!(registers.power.current(), TypeCCurrent::PdContract);
    // A mode that is entered but not yet connected leaves the USB state alone.
    assert_state(Mock::new(HOST, 1, 3, 0, LINK | USB2), PortState::Usb2);
}

#[test]
fn nothing_usable_attached() {
    // All zero, port disabled, and a powered cable without a partner.
    for status in [0, 1 << 1, 4 << 1, PLUG | 1 << 1, PLUG | 4 << 1] {
        assert_state(Mock::new(status, 0, 0, 0, 0), PortState::Disconnected);
    }
}

#[test]
fn attached_without_a_documented_mode() {
    let cases = [
        (Mock::host(0), UnknownReason::NoDataMode),
        (Mock::new(PLUG | 2 << 1, 0, 0, 0, 0), UnknownReason::AudioAccessory),
        (Mock::new(PLUG | 3 << 1, 0, 0, 0, 0), UnknownReason::DebugAccessory),
        (Mock::new(PLUG | 5 << 1, 0, 0, 0, 0), UnknownReason::ReservedConnection),
    ];
    for (mock, reason) in cases {
        assert_state(mock, PortState::Unknown(reason));
    }
    for position in [12, 13, 14, 15, 19, 21, 22, 30, 31] {
        for mode in [USB2, USB3, DP_ON | pins(1), TBT_ON] {
            let reason = UnknownReason::ReservedDataBits(1 << position);
            assert_state(Mock::host(LINK | mode | 1 << position), PortState::Unknown(reason));
        }
    }
}

#[test]
fn contradictions_are_disconnected() {
    use Contradiction::*;
    let dp = LINK | DP_ON | pins(1);
    let cases = [
        (Mock::new(HOST & !PLUG, 1, 3, 0, dp), PlugAndConnection),
        (Mock::new(PLUG, 0, 0, 0, 0), PlugAndConnection),
        (Mock::new(0, 0, 3, 0, dp), PartnerAndStatus),
        (Mock::new(0, 1, 0, 0, 0), PartnerAndStatus),
        (Mock::new(HOST, 0, 3, 0, dp), PartnerAndStatus),
        (Mock::new(HOST, 1, 3, 0, dp & !LINK), DataConnectionAndModes),
        (Mock::host(LINK), DataConnectionAndModes),
        (Mock::new(HOST | FLIPPED, 1, 3, 0, dp), Orientation),
        (Mock::new(HOST, 1, 3, 0, dp | LINK_FLIPPED), Orientation),
        (Mock::new(HOST, 1, 3, 0, dp | UFP), DataRole),
        (Mock::new(HOST, 0b11, 3, 0, dp), PowerRole),
        (Mock::host(dp | TBT_ON), ExclusiveModes),
        (Mock::host(LINK | TBT_ON | USB3), ExclusiveModes),
        (Mock::new(HOST, 1, 3, 3, dp), ExclusiveModes),
        (Mock::new(HOST, 1, 0, 0, dp), ModeNotEntered),
        (Mock::new(HOST, 1, 1, 0, dp), ModeNotEntered),
        (Mock::new(HOST, 1, 2, 0, dp), ModeNotEntered),
        (Mock::new(HOST, 1, 0, 1, LINK | TBT_ON), ModeNotEntered),
        (Mock::new(HOST, 1, 0, 2, LINK | TBT_ON), ModeNotEntered),
    ];
    for (mock, contradiction) in cases {
        assert_contradiction(mock, contradiction);
    }
}

#[test]
fn reported_errors_are_disconnected() {
    let dp = LINK | DP_ON | pins(1);
    assert_fault(Mock::new(HOST | 1 << 16, 1, 3, 0, dp), Fault::Overcurrent);
    assert_fault(Mock::host(dp | 1 << 3), Fault::Overcurrent);
    assert_fault(Mock::new(HOST, 1, 0, 3 | 5 << 2, LINK | TBT_ON), Fault::Thunderbolt(5));
}

#[test]
fn unknown_chips_and_buses_are_refused_without_a_read() {
    let mut mock = Mock::host(LINK | USB2);
    for chip in [0, 0x6040, 0x8140, 0x8142, 0x8152, u32::MAX] {
        assert_eq!(PortObserver::new(chip, &mut mock).err(), Some(Refusal::UnknownChip(chip)));
    }
    let wrong = Refusal::WrongBus { expected: Bus::I2c, actual: Bus::Spmi };
    assert_eq!(PortObserver::new(0x8112, &mut mock).err(), Some(wrong));
    assert!(mock.reads.is_empty());
}

#[test]
fn a_controller_outside_its_application_is_refused() {
    let cases = [
        (*b"BOOT", Mode::Boot),
        (*b"BIST", Mode::SelfTest),
        (*b"DISC", Mode::Disconnect),
        (*b"APP\0", Mode::Other(*b"APP\0")),
        ([0; 4], Mode::Other([0; 4])),
    ];
    for (bytes, mode) in cases {
        let mut mock = Mock::host(LINK | USB2).with(MODE, &bytes);
        let seen = PortObserver::new(0x8132, &mut mock).ok().unwrap().observe();
        assert_eq!((seen.state, seen.fault), (PortState::Disconnected, Some(Fault::NotRunning(mode))));
        assert_eq!(mock.reads, [MODE]);
    }
}

const REGISTERS: [(u8, Register, usize); 6] = [
    (MODE, Register::Mode, 4),
    (STATUS, Register::Status, 4),
    (POWER, Register::PowerStatus, 2),
    (DP, Register::DpStatus, 17),
    (TBT, Register::ThunderboltStatus, 13),
    (DATA, Register::DataStatus, 4),
];

#[test]
fn all_ones_and_wrong_lengths_are_disconnected() {
    for (number, register, expected) in REGISTERS {
        let mock = || Mock::host(LINK | DP_ON | pins(1));
        assert_fault(mock().with(number, &vec![0xff; expected]), Fault::AllOnes(register));
        // Unallocated, one byte short, one byte long.
        let bytes = mock().registers[&number].clone();
        for actual in [0, expected - 1, expected + 1] {
            let mut changed = bytes.clone();
            changed.resize(actual, 0);
            assert_fault(mock().with(number, &changed), Fault::Length { register, expected, actual });
        }
    }
}

#[test]
fn a_floating_i2c_bus_is_disconnected() {
    struct Floating;
    impl I2cReadBus for Floating {
        fn read_from(&mut self, _: u8, out: &mut [u8]) -> Result<(), TransportError> {
            out.fill(0xff);
            Ok(())
        }
    }
    let seen = PortObserver::new(0x8122, I2cTransport::new(Floating)).ok().unwrap().observe();
    assert_eq!((seen.state, seen.fault), (PortState::Disconnected, Some(Fault::AllOnes(Register::Mode))));
    let mut long = [0; MAX_REGISTER_LEN + 1];
    assert_eq!(I2cTransport::new(Floating).read_register(MODE, &mut long), Err(TransportError::Bus));
}

#[test]
fn a_transport_error_at_any_read_is_disconnected() {
    for (read, number) in ORDER.into_iter().enumerate() {
        let register = REGISTERS.into_iter().find(|entry| entry.0 == number).unwrap().1;
        for error in [TransportError::Timeout, TransportError::NoAcknowledge, TransportError::Bus] {
            let mock = Mock::host(LINK | DP_ON | pins(1)).before(read, Event::Fail(error));
            let seen = observe(mock);
            assert_eq!(seen.fault, Some(Fault::Transport { register, error }));
            assert_eq!(seen.registers, None);
        }
    }
}

#[test]
fn an_unplug_at_any_read_is_disconnected() {
    for mode in [USB2, USB3, DP_ON | pins(1), TBT_ON] {
        for read in 0..ORDER.len() {
            let seen = observe(Mock::host(LINK | mode).before(read, Event::Unplug));
            assert_eq!(seen.state, PortState::Disconnected);
            // Before the first status read the port is simply empty.
            let fault = (read > 1).then_some(Fault::ChangedDuringRead);
            assert_eq!(seen.fault, fault, "read {read}");
        }
    }
}

#[test]
fn only_connection_changes_disturb_an_observation() {
    let dp = LINK | DP_ON | pins(1);
    let flipped = Mock::host(dp).before(6, Event::Set(DATA, dp | LINK_FLIPPED));
    assert_fault(flipped, Fault::ChangedDuringRead);
    // VBUS may settle while the registers are read.
    let vbus = observe(Mock::host(LINK | USB2).before(7, Event::Set(STATUS, HOST | 1 << 20)));
    assert_eq!(vbus.state, PortState::Usb2);
    assert_eq!(vbus.registers.unwrap().status.vbus(), Vbus::Safe5V);
}
