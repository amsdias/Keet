//! The decisions behind WASAPI exclusive mode (`wasapi_out.rs`), kept free of
//! COM so they compile — and their tests run — on every platform. CI tests on
//! Linux, where `wasapi_out` itself does not even build.
#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

// AUDCLNT_E_* HRESULTs (values from windows-rs 0.62, Win32::Media::Audio).
pub const E_DEVICE_IN_USE: u32 = 0x8889_000A;
pub const E_BUFFER_SIZE_NOT_ALIGNED: u32 = 0x8889_0019;

/// Sample layouts tried, most precise first: (bits stored, bits used).
/// 24-in-32 is the common USB DAC layout; packed 24 and 16 are fallbacks.
pub const LAYOUTS: [(u16, u16); 4] = [(32, 32), (32, 24), (24, 24), (16, 16)];

/// Rates probed for exclusive-mode support.
pub const RATES: [u32; 10] = [
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000, 705_600, 768_000,
];

/// Another program holds the device exclusively: worth a plain message, not a
/// fallback that cannot help.
pub fn is_busy(code: Option<u32>) -> bool {
    code == Some(E_DEVICE_IN_USE)
}

/// Initialize refused the period; the documented recovery is to re-create the
/// client with the aligned buffer's period (Intel HDA).
pub fn needs_realign(code: Option<u32>) -> bool {
    code == Some(E_BUFFER_SIZE_NOT_ALIGNED)
}

/// An error line: the step, the HRESULT in hex, then Windows' text. AUDCLNT
/// codes often have no message text at all, so the code must be kept — a bare
/// "exclusive mode: open: " says nothing.
pub fn error_message(what: &str, code: Option<u32>, text: &str) -> String {
    match code {
        Some(h) => format!("{what}: {h:#010x} {text}"),
        None => format!("{what}: {text}"),
    }
    .trim_end()
    .to_string()
}

/// The most precise layout the device accepts.
pub fn pick_layout(mut accepts: impl FnMut((u16, u16)) -> bool) -> Option<(u16, u16)> {
    LAYOUTS.iter().copied().find(|&l| accepts(l))
}

/// One layout's answer to the exclusive format check.
pub enum Check {
    Ok,
    /// Accepted once the channel mask or WAVEFORMATEX form was adjusted.
    OkWithQuirks,
    /// Refused, with the HRESULT (or error text) of the plain check.
    Refused(String),
}

/// Header of the `--list-devices --verbose` exclusive-mode table.
pub fn report_header(channels: u16) -> String {
    format!("exclusive ({channels} ch): rate  check[32/32 32/24 24/24 16/16]  open")
}

/// One rate's row: every layout's check, then what a real open did.
pub fn report_row(rate: u32, checks: &[Check], opened: Result<(u16, u16), &str>) -> String {
    let checks: Vec<String> = checks
        .iter()
        .map(|c| match c {
            Check::Ok => "ok".to_string(),
            Check::OkWithQuirks => "ok*".to_string(),
            Check::Refused(code) => code.clone(),
        })
        .collect();
    let opened = match opened {
        Ok((store, valid)) => format!("ok ({store}/{valid})"),
        Err(e) => e.trim_start_matches("exclusive mode: ").to_string(),
    };
    format!("  {rate}: {}  {opened}", checks.join(" "))
}

/// A render endpoint as Windows describes it, in any state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// The WASAPI endpoint id, `{0.0.0.00000000}.{guid}`.
    pub id: String,
    /// `PKEY_Device_ContainerId`: the physical device it belongs to.
    pub container: Option<String>,
    /// `PKEY_Device_DeviceDesc`, e.g. `Speakers`.
    pub description: String,
}

/// Windows' "this computer" container. Every built-in output and every
/// virtual device (Realtek, S/PDIF, SteelSeries Sonar) sits in it, so it
/// says nothing about which device an endpoint belongs to.
pub const SYSTEM_CONTAINER: &str = "00000000-0000-0000-ffff-ffffffffffff";

/// The endpoint that replaced `gone`: the one active endpoint of the same
/// physical device (container) with the same description. Focusrite's ASIO
/// driver re-creates the Scarlett's endpoint under a new id on every clock
/// change, and exclusive mode looked for the old id in vain. The
/// description must match too: another output of the same interface (a
/// "Line 3-4" beside "Speakers") is not it. Several that could be it, or
/// the system container: none.
pub fn successor<'a>(gone: &Endpoint, active: &'a [Endpoint]) -> Option<&'a Endpoint> {
    // A description that could not be read comes back empty: two such
    // endpoints are not known to be the same output.
    if gone.description.trim().is_empty() {
        return None;
    }
    let container = gone.container.as_deref().map(bare).filter(|c| !c.eq_ignore_ascii_case(SYSTEM_CONTAINER))?;
    let mut found = active.iter().filter(|e| {
        e.id != gone.id
            && e.description == gone.description
            && e.container.as_deref().is_some_and(|c| bare(c).eq_ignore_ascii_case(container))
    });
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// A GUID as text, without its braces.
fn bare(guid: &str) -> &str {
    guid.trim().trim_start_matches('{').trim_end_matches('}')
}

/// The WASAPI endpoint id inside a `device_key` (cpal's id: `wasapi:` + it).
pub fn endpoint_id_of_key(key: &str) -> &str {
    key.strip_prefix("wasapi:").unwrap_or(key)
}

/// The last successor lookup, kept while the listed endpoints stay the
/// same: the answer depends only on them (and on the gone endpoint, whose
/// properties Windows keeps). `watch_exclusive_home` asks every 2 s while
/// a device is away, and each lookup costs a COM thread.
#[derive(Debug, Default)]
pub struct SuccessorMemo {
    last: Option<(String, Vec<String>, Option<String>)>,
}

impl SuccessorMemo {
    pub const fn new() -> Self {
        SuccessorMemo { last: None }
    }

    /// The answer kept for `gone` among exactly these `listed` ids (any order).
    pub fn get(&self, gone: &str, listed: &[String]) -> Option<Option<String>> {
        let (g, ids, answer) = self.last.as_ref()?;
        (g == gone && *ids == sorted(listed)).then(|| answer.clone())
    }

    pub fn put(&mut self, gone: &str, listed: &[String], answer: Option<String>) {
        self.last = Some((gone.to_string(), sorted(listed), answer));
    }
}

fn sorted(ids: &[String]) -> Vec<String> {
    let mut v = ids.to_vec();
    v.sort();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_keep_their_hresult_even_without_text() {
        assert_eq!(error_message("exclusive mode: open", Some(0x8889_000F), ""), "exclusive mode: open: 0x8889000f");
        assert_eq!(
            error_message("exclusive mode: open", Some(0x8889_000A), "Device in use"),
            "exclusive mode: open: 0x8889000a Device in use"
        );
        assert_eq!(error_message("exclusive mode: device", None, "not found"), "exclusive mode: device: not found");
    }

    #[test]
    fn error_codes_are_classified() {
        assert!(is_busy(Some(0x8889_000A)));
        assert!(!is_busy(Some(0x8889_0008)) && !is_busy(None));
        assert!(needs_realign(Some(0x8889_0019)));
        assert!(!needs_realign(Some(0x8889_000A)));
    }

    #[test]
    fn the_most_precise_accepted_layout_wins() {
        assert_eq!(pick_layout(|_| true), Some((32, 32)));
        // The Scarlett: refuses 32/32, accepts packed 24 and 16.
        assert_eq!(pick_layout(|l| l == (24, 24) || l == (16, 16)), Some((24, 24)));
        // The FiiO KA17: refuses packed 24 only.
        assert_eq!(pick_layout(|l| l != (24, 24)), Some((32, 32)));
        assert_eq!(pick_layout(|_| false), None);
    }

    #[test]
    fn report_rows_read_like_the_diagnostic_that_found_the_driver_lock() {
        assert_eq!(report_header(2), "exclusive (2 ch): rate  check[32/32 32/24 24/24 16/16]  open");
        let refused = || Check::Refused("0x88890008".into());
        assert_eq!(
            report_row(44_100, &[refused(), refused(), refused(), refused()], Err("exclusive mode: open: 0x8889000f")),
            "  44100: 0x88890008 0x88890008 0x88890008 0x88890008  open: 0x8889000f"
        );
        assert_eq!(
            report_row(96_000, &[refused(), refused(), Check::Ok, Check::OkWithQuirks], Ok((24, 24))),
            "  96000: 0x88890008 0x88890008 ok ok*  ok (24/24)"
        );
    }

    fn ep(id: &str, container: Option<&str>, description: &str) -> Endpoint {
        Endpoint { id: id.into(), container: container.map(Into::into), description: description.into() }
    }

    /// The Scarlett 2i2 Gen 4's container, as the registry showed it on 2026-12-15.
    const SCARLETT: &str = "98cd7746-9af5-11f1-b50b-e8bfb8e4e1b0";

    #[test]
    fn a_recreated_endpoint_is_found_by_its_device() {
        let gone = ep("{0.0.0.00000000}.{dd373a48-487b-49c8-81df-dcdccead7d95}", Some(SCARLETT), "Speakers");
        let active = [
            ep("{0.0.0.00000000}.{5f832f0b-0ff8-48d5-8c6b-3b0504ea660f}", Some(SYSTEM_CONTAINER), "SteelSeries Sonar - Media"),
            // Windows' own spelling: braces, capitals.
            ep("{0.0.0.00000000}.{9cb0a890-5c9b-4417-ab13-b187dd494c14}", Some("{98CD7746-9AF5-11F1-B50B-E8BFB8E4E1B0}"), "Speakers"),
        ];
        assert_eq!(
            successor(&gone, &active).map(|e| e.id.as_str()),
            Some("{0.0.0.00000000}.{9cb0a890-5c9b-4417-ab13-b187dd494c14}")
        );
    }

    #[test]
    fn virtual_and_built_in_devices_have_no_successor() {
        // Sonar, Realtek and S/PDIF all sit in Windows' "this computer" container.
        let gone = ep("a", Some(SYSTEM_CONTAINER), "SteelSeries Sonar - Media");
        assert_eq!(successor(&gone, &[ep("b", Some(SYSTEM_CONTAINER), "SteelSeries Sonar - Media")]), None);
        assert_eq!(successor(&ep("a", None, "Speakers"), &[ep("b", None, "Speakers")]), None);
    }

    #[test]
    fn another_output_of_the_same_device_is_not_taken() {
        let gone = ep("a", Some(SCARLETT), "Speakers");
        assert_eq!(successor(&gone, &[ep("b", Some(SCARLETT), "Line 3-4")]), None);
        assert_eq!(
            successor(&gone, &[ep("b", Some(SCARLETT), "Speakers"), ep("c", Some(SCARLETT), "Speakers")]),
            None,
            "two could be it"
        );
        assert_eq!(successor(&gone, &[ep("a", Some(SCARLETT), "Speakers")]), None, "not its own successor");
    }

    #[test]
    fn an_endpoint_id_is_read_from_a_device_key() {
        let id = "{0.0.0.00000000}.{dd373a48-487b-49c8-81df-dcdccead7d95}";
        assert_eq!(endpoint_id_of_key(&format!("wasapi:{id}")), id);
        assert_eq!(endpoint_id_of_key(id), id);
    }

    #[test]
    fn an_endpoint_with_no_name_has_no_successor() {
        // An unreadable description reads as "": two of those are not the same output.
        assert_eq!(successor(&ep("a", Some(SCARLETT), ""), &[ep("b", Some(SCARLETT), "")]), None);
        assert_eq!(successor(&ep("a", Some(SCARLETT), " "), &[ep("b", Some(SCARLETT), " ")]), None);
    }

    #[test]
    fn a_successor_is_looked_up_again_only_when_the_endpoints_change() {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut memo = SuccessorMemo::new();
        assert_eq!(memo.get("gone", &ids(&["a", "b"])), None, "nothing looked up yet");
        memo.put("gone", &ids(&["a", "b"]), None);
        assert_eq!(memo.get("gone", &ids(&["b", "a"])), Some(None), "the same endpoints, in any order");
        assert_eq!(memo.get("gone", &ids(&["a", "b", "c"])), None, "one appeared");
        assert_eq!(memo.get("other", &ids(&["a", "b"])), None, "another device");
        memo.put("gone", &ids(&["a", "c"]), Some("c".into()));
        assert_eq!(memo.get("gone", &ids(&["c", "a"])), Some(Some("c".into())));
    }
}
