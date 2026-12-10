use dicom_object::{open_file, DefaultDicomObject, Tag};
use dicom_object::mem::InMemElement;
use blake3;
use chrono::{NaiveDate, Duration, NaiveTime, Timelike};
use dicom_core::header::{VR, Header};
use dicom_core::value::{Value, PixelFragmentSequence, InMemFragment};
use dicom_core::value::fragments::Fragments;
use dicom_core::DataElement;
use num_bigint::BigUint;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::fs;
use charls::{CharLS, FrameInfo};

fn hash_bytes(input: &str) -> [u8; 16] {
    let mut out = [0u8; 16];
    let h = blake3::hash(input.as_bytes());
    out.copy_from_slice(&h.as_bytes()[..16]);
    out
}

fn uid_from_hash_bytes(bytes: &[u8]) -> String {
    let num = BigUint::from_bytes_be(bytes);
    format!("2.25.{}", num)
}

fn hash_uid(orig: &str, seed: Option<&str>) -> String {
    let key = match seed {
        Some(s) if !s.is_empty() => format!("{}:{}", s, orig),
        _ => orig.to_string(),
    };
    let hb = hash_bytes(&key);
    uid_from_hash_bytes(&hb)
}

fn shift_date_by_patient(patient_key: &str, seed: Option<&str>) -> i64 {
    let key = match seed {
        Some(s) if !s.is_empty() => format!("{}:{}", s, patient_key),
        _ => patient_key.to_string(),
    };
    let h = blake3::hash(key.as_bytes());
    let v = u64::from_le_bytes({
        let mut b = [0u8; 8];
        b.copy_from_slice(&h.as_bytes()[..8]);
        b
    });
    let range = 3650i64 * 2 + 1;
    let offset = (v % (range as u64)) as i64 - 3650;
    offset
}

fn minute_offset_by_patient(patient_key: &str, seed: Option<&str>) -> i64 {
    let key = match seed {
        Some(s) if !s.is_empty() => format!("{}:{}", s, patient_key),
        _ => patient_key.to_string(),
    };
    let h = blake3::hash(key.as_bytes());
    let v = u64::from_le_bytes({
        let mut b = [0u8; 8];
        b.copy_from_slice(&h.as_bytes()[..8]);
        b
    });
    // produce a signed offset roughly centered around zero in range [-720,719]
    let raw = (v % 1440) as i64;
    raw - 720
}

fn vr_is_safe_private(vr: VR) -> bool {
    matches!(vr,
        VR::US | VR::SS | VR::UL | VR::SL | VR::FL | VR::FD |
        VR::IS | VR::DS | VR::CS |
        VR::DA | VR::DT | VR::TM
    )
}

fn sanitize_text_field(s: &str, orig_name: &str, orig_pid: &str, shift_days: i64) -> String {
    let mut out_tokens: Vec<String> = Vec::new();
    let name_lc = orig_name.trim().to_lowercase();
    // Individual name parts (e.g. "Doe", "John"). Parts shorter than three
    // characters (common in short surnames such as "Ng" or "Li") only match a
    // whole token: matching them as substrings would erase ordinary clinical
    // words like "lung" or "findings" from preserved descriptions. Longer
    // parts are still matched as substrings (e.g. "Doe" in "Doe's").
    let name_parts: Vec<String> = name_lc
        .split(|c: char| !c.is_alphanumeric())
        .filter(|p| p.chars().count() >= 2 && *p != "anon")
        .map(|p| p.to_string())
        .collect();
    let pid_lc = orig_pid.trim().to_lowercase();
    for tok in s.split_whitespace() {
        let t = tok.trim_matches(|c: char| !c.is_alphanumeric() && c != '@' && c != '.' && c != '-');
        if t.is_empty() { continue; }
        let tl = t.to_lowercase();
        let matches_name_part = name_parts.iter().any(|part| {
            if part.chars().count() >= 3 {
                tl.contains(part)
            } else {
                tl == *part
            }
        });
        if matches_name_part { continue; }
        if !pid_lc.is_empty() && tl.contains(&pid_lc) { continue; }
        if tl.contains('@') && tl.contains('.') { continue; }
        // check for 8-digit YYYYMMDD dates and replace with shifted date
        if t.len() == 8 && t.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(dt) = NaiveDate::parse_from_str(t, "%Y%m%d") {
                let shifted = dt + Duration::days(shift_days);
                out_tokens.push(shifted.format("%Y%m%d").to_string());
                continue;
            } else {
                // if not a valid date, drop if it's long numeric
                continue;
            }
        }
        let digits_only: String = t.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits_only.len() >= 6 { continue; }
        out_tokens.push(tok.to_string());
    }
    out_tokens.join(" ").trim().to_string()
}

fn process_inmem_top<D: dicom_core::DataDictionary + Clone>(
    ds: &mut dicom_object::InMemDicomObject<D>,
    patient_key: &str,
    preserve_private: bool,
    seed: Option<&str>,
    clear_tags: &Vec<Tag>,
    date_tags: &Vec<Tag>,
    map: &mut HashMap<String,String>,
    text_vrs: &Vec<VR>,
    vr_whitelist: &Vec<Tag>
) {
    let mut to_remove: Vec<Tag> = Vec::new();
    let mut seq_tags: Vec<Tag> = Vec::new();
    let mut puts: Vec<(Tag, VR, String)> = Vec::new();

    let tags: Vec<Tag> = ds.iter().map(|el| el.tag()).collect();
    for t in tags {
        // fetch element fresh each iteration to avoid holding an immutable borrow across the loop
        let group = t.0;
        let el = match ds.element(t) {
            Ok(e) => e,
            Err(_) => continue,
        };

        if (group & 1) == 1 {
            if preserve_private {
                // MITRA special-case
                let mitra_group = 0x0031u16;
                let mitra_element_low = 0x0020u16;
                if group == mitra_group && (t.1 & 0x00FF) == mitra_element_low {
                    let private_tag_group = (t.1 >> 8) as u16;
                    let creator_tag = Tag(mitra_group, private_tag_group);
                    if let Ok(creator_el) = ds.element(creator_tag) {
                        if let Ok(s) = creator_el.to_str() {
                            if s == "MITRA LINKED ATTRIBUTES 1.0" {
                                let orig = el.to_str().ok().map(|s| s.to_string()).unwrap_or_else(|| String::new());
                                let new_uid = hash_uid(&orig, seed);
                                puts.push((t, VR::LO, new_uid));
                                continue;
                            }
                        }
                    }
                }

                // Private creator IDs are in elements 0x0010..0x00FF; always keep those
                if !(t.1 >= 0x0010 && t.1 <= 0x00FF) && !vr_is_safe_private(el.vr()) {
                    to_remove.push(t);
                    continue;
                }

                // For preserved private tags: scan for date/time-like values and shift them,
                // but do not perform general clearing/hashing of other VRs.
                if el.vr() == VR::DA || date_tags.contains(&t) {
                    if let Ok(s) = el.to_str() {
                        if s.len() >= 8 {
                            let date_part = &s[0..8];
                            if let Ok(dt) = NaiveDate::parse_from_str(date_part, "%Y%m%d") {
                                let shifted = dt + Duration::days(shift_date_by_patient(patient_key, seed));
                                let new = shifted.format("%Y%m%d").to_string();
                                puts.push((t, VR::DA, new));
                                continue;
                            }
                        }
                    }
                }

                if el.vr() == VR::DT {
                    if let Ok(s) = el.to_str() {
                        if s.len() >= 8 {
                            let date_part = &s[0..8];
                            if let Ok(dt) = NaiveDate::parse_from_str(date_part, "%Y%m%d") {
                                let shifted = dt + Duration::days(shift_date_by_patient(patient_key, seed));
                                let new_date = shifted.format("%Y%m%d").to_string();
                                let mut new = s.to_string();
                                new.replace_range(0..8, &new_date);
                                puts.push((t, VR::DT, new));
                                continue;
                            }
                        }
                    }
                }

                if el.vr() == VR::TM || t == Tag(0x0010,0x0032) {
                    if let Ok(s) = el.to_str() {
                        let patterns = ["%H%M%S", "%H%M", "%H:%M:%S"];
                        let mut parsed: Option<NaiveTime> = None;
                        for p in &patterns {
                            if let Ok(tm) = NaiveTime::parse_from_str(&s, p) {
                                parsed = Some(tm);
                                break;
                            }
                        }
                        if let Some(tm) = parsed {
                            let minutes = minute_offset_by_patient(patient_key, seed);
                            let shifted_time = tm + Duration::minutes(minutes);
                            let secs = shifted_time.num_seconds_from_midnight();
                            let new = NaiveTime::from_num_seconds_from_midnight_opt(secs, 0).map(|t| t.format("%H%M%S").to_string()).unwrap_or_else(|| s.to_string());
                            puts.push((t, VR::TM, new));
                            continue;
                        }
                    }
                }

                // leave other safe private tags untouched
                continue;
            }
            to_remove.push(t);
            continue;
        }

        if clear_tags.contains(&t) {
            if el.vr() == VR::SQ {
                to_remove.push(t);
            } else {
                puts.push((t, el.vr(), "".to_string()));
            }
            continue;
        }

        if el.vr() == VR::UI {
            if t == Tag(0x0008, 0x0016) || t == Tag(0x0008, 0x1150) {
                continue;
            }
            if let Ok(s) = el.to_str() {
                let new_uid = hash_uid(s.as_ref(), seed);
                map.insert(format!("UID:{}", s), new_uid.clone());
                puts.push((t, VR::UI, new_uid));
                continue;
            }
        }

        if text_vrs.contains(&el.vr()) {
            if !vr_whitelist.contains(&t) {
                // default behavior: blank non-whitelisted text VRs
                puts.push((t, el.vr(), "".to_string()));
                continue;
            }
            // For whitelisted text tags (preserved descriptive fields), sanitize content
            // but skip patient name/id which are handled separately.
            if t == Tag(0x0010,0x0010) || t == Tag(0x0010,0x0020) {
                continue;
            }
            // derive original patient name/id from map keys if available
            let mut orig_name = String::new();
            let mut orig_pid = String::new();
            for k in map.keys() {
                if k.starts_with("PatientName:") {
                    orig_name = k["PatientName:".len()..].to_string();
                }
                if k.starts_with("PatientID:") {
                    orig_pid = k["PatientID:".len()..].to_string();
                }
            }
            if let Ok(s) = el.to_str() {
                let cleaned = sanitize_text_field(&s, &orig_name, &orig_pid, shift_date_by_patient(patient_key, seed));
                puts.push((t, el.vr(), cleaned));
            } else {
                puts.push((t, el.vr(), "".to_string()));
            }
            continue;
        }

        if el.vr() == VR::DA || date_tags.contains(&t) {
            if let Ok(s) = el.to_str() {
                if s.len() >= 8 {
                    let date_part = &s[0..8];
                    if let Ok(dt) = NaiveDate::parse_from_str(date_part, "%Y%m%d") {
                        let shifted = dt + Duration::days(shift_date_by_patient(patient_key, seed));
                        let new = shifted.format("%Y%m%d").to_string();
                        puts.push((t, VR::DA, new));
                        continue;
                    }
                }
            }
        }

        if el.vr() == VR::DT {
            if let Ok(s) = el.to_str() {
                if s.len() >= 8 {
                    let date_part = &s[0..8];
                    if let Ok(dt) = NaiveDate::parse_from_str(date_part, "%Y%m%d") {
                        let shifted = dt + Duration::days(shift_date_by_patient(patient_key, seed));
                        let new_date = shifted.format("%Y%m%d").to_string();
                        let mut new = s.to_string();
                        new.replace_range(0..8, &new_date);
                        puts.push((t, VR::DT, new));
                        continue;
                    }
                }
            }
        }

        if el.vr() == VR::TM || t == Tag(0x0010,0x0032) {
            if let Ok(s) = el.to_str() {
                let patterns = ["%H%M%S", "%H%M", "%H:%M:%S"];
                let mut parsed: Option<NaiveTime> = None;
                for p in &patterns {
                    if let Ok(tm) = NaiveTime::parse_from_str(&s, p) {
                        parsed = Some(tm);
                        break;
                    }
                }
                if let Some(tm) = parsed {
                    let minutes = minute_offset_by_patient(patient_key, seed);
                    let shifted_time = tm + Duration::minutes(minutes);
                    let secs = shifted_time.num_seconds_from_midnight();
                    let new = NaiveTime::from_num_seconds_from_midnight_opt(secs, 0).map(|t| t.format("%H%M%S").to_string()).unwrap_or_else(|| s.to_string());
                    puts.push((t, VR::TM, new));
                    continue;
                }
            }
        }

        if el.vr() == VR::SQ {
            seq_tags.push(t);
        }
    }

    for t in to_remove {
        let _ = ds.remove_element(t);
    }

    for (t, vr, val) in puts {
        let _ = ds.put_str(t, vr, &val);
    }

    for t in seq_tags {
        let _ = ds.update_value(t, |v| {
            if let Some(items) = v.items_mut() {
                for item in items.iter_mut() {
                    process_inmem_top(item, patient_key, preserve_private, seed, clear_tags, date_tags, map, text_vrs, vr_whitelist);
                }
            }
        });
    }
}

fn process_file<D: dicom_core::DataDictionary + Clone>(
    ds: &mut dicom_object::FileDicomObject<dicom_object::InMemDicomObject<D>>,
    patient_key: &str,
    preserve_private: bool,
    seed: Option<&str>,
    clear_tags: &Vec<Tag>,
    date_tags: &Vec<Tag>,
    map: &mut HashMap<String,String>,
    text_vrs: &Vec<VR>,
    vr_whitelist: &Vec<Tag>
) {
    let mut to_remove: Vec<Tag> = Vec::new();
    let mut seq_tags: Vec<Tag> = Vec::new();
    let mut puts: Vec<(Tag, VR, String)> = Vec::new();

    let tags: Vec<Tag> = ds.iter().map(|el| el.tag()).collect();
    for t in tags {
        // fetch element fresh each iteration to avoid holding an immutable borrow across the loop
        let group = t.0;
        let el = match ds.element(t) {
            Ok(e) => e,
            Err(_) => continue,
        };
        if (group & 1) == 1 {
            if preserve_private {
                // MITRA global patient id special-case at file-level
                let mitra_group = 0x0031u16;
                let mitra_element_low = 0x0020u16;
                if group == mitra_group && (t.1 & 0x00FF) == mitra_element_low {
                    let private_tag_group = (t.1 >> 8) as u16;
                    let creator_tag = Tag(mitra_group, private_tag_group);
                    if let Ok(creator_el) = ds.element(creator_tag) {
                        if let Ok(s) = creator_el.to_str() {
                            if s == "MITRA LINKED ATTRIBUTES 1.0" {
                                if let Ok(elv) = ds.element(t) {
                                    let orig = elv.to_str().ok().map(|s| s.to_string()).unwrap_or_else(|| String::new());
                                    let new_uid = hash_uid(&orig, seed);
                                    puts.push((t, VR::LO, new_uid.clone()));
                                    map.insert(format!("UID:{}", orig), new_uid.clone());
                                }
                                continue;
                            }
                        }
                    }
                }

                // For preserved private tags: scan for date/time-like values and shift them,
                // but do not perform general clearing/hashing of other VRs.
                if let Ok(elv) = ds.element(t) {
                    if elv.vr() == VR::DA || date_tags.contains(&t) {
                        if let Ok(s) = elv.to_str() {
                            if s.len() >= 8 {
                                let date_part = &s[0..8];
                                if let Ok(dt) = NaiveDate::parse_from_str(date_part, "%Y%m%d") {
                                    let shifted = dt + Duration::days(shift_date_by_patient(patient_key, seed));
                                    let new = shifted.format("%Y%m%d").to_string();
                                    puts.push((t, VR::DA, new));
                                    continue;
                                }
                            }
                        }
                    }

                    if elv.vr() == VR::DT {
                        if let Ok(s) = elv.to_str() {
                            if s.len() >= 8 {
                                let date_part = &s[0..8];
                                if let Ok(dt) = NaiveDate::parse_from_str(date_part, "%Y%m%d") {
                                    let shifted = dt + Duration::days(shift_date_by_patient(patient_key, seed));
                                    let new_date = shifted.format("%Y%m%d").to_string();
                                    let mut new = s.to_string();
                                    new.replace_range(0..8, &new_date);
                                    puts.push((t, VR::DT, new));
                                    continue;
                                }
                            }
                        }
                    }

                    if elv.vr() == VR::TM || t == Tag(0x0010,0x0032) {
                        if let Ok(s) = elv.to_str() {
                            let patterns = ["%H%M%S", "%H%M", "%H:%M:%S"];
                            let mut parsed: Option<NaiveTime> = None;
                            for p in &patterns {
                                if let Ok(tm) = NaiveTime::parse_from_str(&s, p) {
                                    parsed = Some(tm);
                                    break;
                                }
                            }
                            if let Some(tm) = parsed {
                                let minutes = minute_offset_by_patient(patient_key, seed);
                                let shifted_time = tm + Duration::minutes(minutes);
                                let secs = shifted_time.num_seconds_from_midnight();
                                let new = NaiveTime::from_num_seconds_from_midnight_opt(secs, 0).map(|t| t.format("%H%M%S").to_string()).unwrap_or_else(|| s.to_string());
                                puts.push((t, VR::TM, new));
                                continue;
                            }
                        }
                    }
                }

                // skip all other private tags when preserving (do not blank)
                continue;
            }
            to_remove.push(t);
            continue;
        }
        if clear_tags.contains(&t) {
            if el.vr() == VR::SQ {
                to_remove.push(t);
            } else {
                puts.push((t, el.vr(), "".to_string()));
            }
            continue;
        }
        if el.vr() == VR::UI {
            if t == Tag(0x0008, 0x0016) || t == Tag(0x0008, 0x1150) {
                continue;
            }
            if let Ok(s) = el.to_str() {
                let new_uid = hash_uid(s.as_ref(), seed);
                map.insert(format!("UID:{}", s), new_uid.clone());
                puts.push((t, VR::UI, new_uid));
                continue;
            }
        }
        if text_vrs.contains(&el.vr()) {
            if !vr_whitelist.contains(&t) {
                // default behavior: blank non-whitelisted text VRs
                puts.push((t, el.vr(), "".to_string()));
                continue;
            }
            // For whitelisted text tags (preserved descriptive fields), sanitize content
            // but skip patient name/id which are handled separately.
            if t == Tag(0x0010,0x0010) || t == Tag(0x0010,0x0020) {
                continue;
            }
            // derive original patient name/id from map keys if available
            let mut orig_name = String::new();
            let mut orig_pid = String::new();
            for k in map.keys() {
                if k.starts_with("PatientName:") {
                    orig_name = k["PatientName:".len()..].to_string();
                }
                if k.starts_with("PatientID:") {
                    orig_pid = k["PatientID:".len()..].to_string();
                }
            }
            if let Ok(s) = el.to_str() {
                let cleaned = sanitize_text_field(&s, &orig_name, &orig_pid, shift_date_by_patient(patient_key, seed));
                puts.push((t, el.vr(), cleaned));
            } else {
                puts.push((t, el.vr(), "".to_string()));
            }
            continue;
        }
        if el.vr() == VR::DA || date_tags.contains(&t) {
            if let Ok(s) = el.to_str() {
                if s.len() >= 8 {
                    let date_part = &s[0..8];
                    if let Ok(dt) = NaiveDate::parse_from_str(date_part, "%Y%m%d") {
                        let shifted = dt + Duration::days(shift_date_by_patient(patient_key, seed));
                        let new = shifted.format("%Y%m%d").to_string();
                        puts.push((t, VR::DA, new));
                        continue;
                    }
                }
            }
        }
        if el.vr() == VR::DT {
            if let Ok(s) = el.to_str() {
                if s.len() >= 8 {
                    let date_part = &s[0..8];
                    if let Ok(dt) = NaiveDate::parse_from_str(date_part, "%Y%m%d") {
                        let shifted = dt + Duration::days(shift_date_by_patient(patient_key, seed));
                        let new_date = shifted.format("%Y%m%d").to_string();
                        let mut new = s.to_string();
                        new.replace_range(0..8, &new_date);
                        puts.push((t, VR::DT, new));
                        continue;
                    }
                }
            }
        }
        if el.vr() == VR::TM || t == Tag(0x0010,0x0032) {
            if let Ok(s) = el.to_str() {
                let patterns = ["%H%M%S", "%H%M", "%H:%M:%S"];
                let mut parsed: Option<NaiveTime> = None;
                for p in &patterns {
                    if let Ok(tm) = NaiveTime::parse_from_str(&s, p) {
                        parsed = Some(tm);
                        break;
                    }
                }
                if let Some(tm) = parsed {
                    let minutes = minute_offset_by_patient(patient_key, seed);
                    let shifted_time = tm + Duration::minutes(minutes);
                    let secs = shifted_time.num_seconds_from_midnight();
                    let new = NaiveTime::from_num_seconds_from_midnight_opt(secs, 0).map(|t| t.format("%H%M%S").to_string()).unwrap_or_else(|| s.to_string());
                    puts.push((t, VR::TM, new));
                    continue;
                }
            }
        }
        if el.vr() == VR::SQ {
            seq_tags.push(t);
        }
    }

    for t in to_remove {
        let _ = ds.remove_element(t);
    }

    for (t, vr, val) in puts {
        let _ = ds.put_str(t, vr, &val);
    }

    for t in seq_tags {
        let _ = ds.update_value(t, |v| {
            if let Some(items) = v.items_mut() {
                for item in items.iter_mut() {
                    process_inmem_top(item, patient_key, preserve_private, seed, clear_tags, date_tags, map, text_vrs, vr_whitelist);
                }
            }
        });
    }
}

/// De-identification policy applied by the anonymiser.
///
/// The platform exposes the site profile at `GET /api/atlas/dicom_profile`
/// (including numeric tag lists); the uploader fetches it so the upload-time
/// pass and the site's compliance check cannot drift. Without a fetched profile
/// the compiled default below is used (offline installs).
#[derive(Clone, Debug)]
pub struct AnonymizeProfile {
    /// Blank the value (sequences are removed).
    pub clear_tags: Vec<Tag>,
    /// Delete the element outright.
    pub remove_tags: Vec<Tag>,
    /// Retain these text values verbatim (descriptions, coded terminology, …).
    pub keep_tags: Vec<Tag>,
    /// Text VRs that are blanked when not in `keep_tags`.
    pub text_vrs: Vec<VR>,
    /// Inclusive tag-group ranges to remove (`60xx` overlays, `0070` annotations).
    pub remove_groups: Vec<(u16, u16)>,
    /// Remove private tags unless the caller asked to preserve them.
    pub remove_private: bool,
    /// Exact retained values approved by the platform (tag, value). Values in
    /// `keep_tags` that are not listed here are reported by
    /// [`unverified_retained_values`] for local review.
    pub allowed_values: Vec<(Tag, String)>,
    /// Regex approved values from the platform profile, matched
    /// case-insensitively against the normalised retained text.
    pub allowed_patterns: Vec<(Tag, String)>,
}

impl Default for AnonymizeProfile {
    fn default() -> Self {
        Self {
            clear_tags: vec![
                Tag(0x0008,0x0080), Tag(0x0008,0x0081),
                Tag(0x0010,0x1040), Tag(0x0010,0x4000), Tag(0x0008,0x0092), Tag(0x0008,0x0090),
                Tag(0x0008,0x1050), Tag(0x0008,0x1070), Tag(0x0008,0x0050), Tag(0x0020,0x0010),
                Tag(0x0018,0x1000), Tag(0x0018,0x1004), Tag(0x0010,0x2000),
                Tag(0x0010,0x1000), Tag(0x0010,0x1002), Tag(0x0008,0x0094),
                Tag(0x0008,0x1010), Tag(0x0008,0x1040), Tag(0x0008,0x1048), Tag(0x0008,0x1060),
                Tag(0x0008,0x1080), Tag(0x0008,0x1080), Tag(0x0008,0x2111), Tag(0x0010,0x1001),
                Tag(0x0010,0x0040), Tag(0x0010,0x1010), Tag(0x0010,0x1020), Tag(0x0010,0x1030),
                Tag(0x0010,0x1090), Tag(0x0010,0x2160), Tag(0x0010,0x2180), Tag(0x0010,0x21B0),
                Tag(0x0010,0x0030), Tag(0x0010,0x0032), Tag(0x0010,0x0036),
                Tag(0x0010,0x2150), Tag(0x0010,0x2152),
                Tag(0x0020,0x4000), Tag(0x0040,0x0275),
                Tag(0x0008,0x0082), // InstitutionCodeSequence
                Tag(0x0010,0x0024), // IssuerOfPatientIDQualifiersSequence
                Tag(0x0040,0x0031), // LocalEntity
                Tag(0x0040,0x0032), // UniversalEntityID
                Tag(0x0040,0x0033), // UniversalEntityIDType
                Tag(0x0040,0xA730),
            ],
            remove_tags: vec![
                Tag(0x0042,0x0011), // EncapsulatedDocument
                Tag(0x0088,0x0200), // IconImageSequence
            ],
            keep_tags: vec![
                Tag(0x0010,0x0010), Tag(0x0010,0x0020),
                Tag(0x0008,0x1030), Tag(0x0008,0x103E), Tag(0x0008,0x1090), Tag(0x0018,0x1030),
                Tag(0x0008,0x0070), // Manufacturer
                Tag(0x0008,0x0100), Tag(0x0008,0x0102), Tag(0x0008,0x0103), Tag(0x0008,0x0104),
            ],
            text_vrs: vec![VR::UT, VR::LT, VR::ST, VR::SH, VR::LO, VR::PN, VR::UC, VR::UR, VR::AE],
            remove_groups: vec![(0x6000, 0x60FF), (0x0070, 0x0070)],
            remove_private: true,
            allowed_values: Vec::new(),
            allowed_patterns: Vec::new(),
        }
    }
}

fn normalise_retained_value(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn walk_unverified_retained<D: dicom_core::DataDictionary + Clone>(
    dataset: &dicom_object::InMemDicomObject<D>,
    profile: &AnonymizeProfile,
    patterns: &[(Tag, regex::Regex)],
    out: &mut Vec<(Tag, String)>,
) {
    for element in dataset.iter() {
        if let Some(items) = element.value().items() {
            for item in items {
                walk_unverified_retained(item, profile, patterns, out);
            }
            continue;
        }
        let tag = element.tag();
        if !profile.keep_tags.contains(&tag) {
            continue;
        }
        let Ok(text) = element.to_str() else {
            continue;
        };
        let normalised = normalise_retained_value(&text);
        if normalised.is_empty() {
            continue;
        }
        let exact = profile
            .allowed_values
            .iter()
            .any(|(allowed_tag, value)| {
                *allowed_tag == tag && normalise_retained_value(value) == normalised
            });
        let patterned = patterns
            .iter()
            .any(|(allowed_tag, regex)| *allowed_tag == tag && regex.is_match(&normalised));
        if !exact && !patterned {
            out.push((tag, text.trim().to_string()));
        }
    }
}

fn compile_allowed_patterns(profile: &AnonymizeProfile) -> Vec<(Tag, regex::Regex)> {
    profile
        .allowed_patterns
        .iter()
        .filter_map(|(tag, pattern)| {
            regex::RegexBuilder::new(pattern)
                .case_insensitive(true)
                .build()
                .ok()
                .map(|regex| (*tag, regex))
        })
        .collect()
}

/// Retained descriptive values that are not on the profile's value whitelist.
///
/// The site keeps these values but flags the record; the uploader reports them
/// so the operator knows review will be required. Returns unique (tag, value)
/// pairs in tag order.
pub fn unverified_retained_values<D: dicom_core::DataDictionary + Clone>(
    dataset: &dicom_object::InMemDicomObject<D>,
    profile: &AnonymizeProfile,
) -> Vec<(Tag, String)> {
    let mut out = Vec::new();
    let patterns = compile_allowed_patterns(profile);
    walk_unverified_retained(dataset, profile, &patterns, &mut out);
    out.sort_by_key(|(tag, _)| (tag.0, tag.1));
    out.dedup();
    out
}

pub fn anonymize_file(input: &Path, output_dir: &Path, remove_original: bool, preserve_private: bool, permit_burned_in: bool, seed: Option<&str>) -> Result<PathBuf, String> {
    let obj: DefaultDicomObject = open_file(input).map_err(|e| format!("Failed to open DICOM: {}", e))?;
    let (out_path, _obj) = anonymize_object(obj, input, output_dir, remove_original, preserve_private, permit_burned_in, seed)?;
    Ok(out_path)
}

/// Anonymize an already-opened DICOM object and write it to `output_dir`.
///
/// Returns the output path together with the anonymized object (pixel data
/// compressed to JPEG-LS), so callers can read the resulting metadata without
/// re-opening the file.
pub fn anonymize_object(
    obj: DefaultDicomObject,
    input: &Path,
    output_dir: &Path,
    remove_original: bool,
    preserve_private: bool,
    permit_burned_in: bool,
    seed: Option<&str>,
) -> Result<(PathBuf, DefaultDicomObject), String> {
    let profile = AnonymizeProfile::default();
    anonymize_object_with_profile(
        obj,
        input,
        output_dir,
        remove_original,
        preserve_private,
        permit_burned_in,
        seed,
        &profile,
    )
}

/// Anonymize with an explicit platform profile (see [`AnonymizeProfile`]).
pub fn anonymize_object_with_profile(
    mut obj: DefaultDicomObject,
    input: &Path,
    output_dir: &Path,
    remove_original: bool,
    preserve_private: bool,
    permit_burned_in: bool,
    seed: Option<&str>,
    profile: &AnonymizeProfile,
) -> Result<(PathBuf, DefaultDicomObject), String> {
    // Detect Burned In Annotation (0028,0301) and fail unless permitted.
    if let Ok(elem) = obj.element(Tag(0x0028, 0x0301)) {
        if let Ok(s) = elem.to_str() {
            if s.eq_ignore_ascii_case("YES") && !permit_burned_in {
                return Err(format!("Burned In Annotation is YES in {}", input.display()));
            }
        }
    }

    let pat_name = obj.element(Tag(0x0010, 0x0010)).ok().and_then(|e| e.to_str().ok()).map(|s| s.to_string()).unwrap_or_else(|| "ANON".to_string());
    // Capture original PatientID before overwriting (for PHI scanning inside free-text)
    let orig_patient_id = obj.element(Tag(0x0010,0x0020)).ok().and_then(|e| e.to_str().ok()).map(|s| s.to_string()).unwrap_or_else(|| String::new());

    // Patient-level hashes should not vary by study so that the same patient
    // is anonymized consistently across multiple studies. Prefer the original
    // PatientID: it is the stable key across studies, whereas PatientName
    // formatting can differ (for example a trailing ``^^``). Fall back to the
    // name when the ID is empty.
    let patient_key = if orig_patient_id.trim().is_empty() {
        pat_name.trim()
    } else {
        orig_patient_id.trim()
    };
    let name_hash = hash_bytes(&format!("{}:{}", seed.unwrap_or(""), patient_key));
    let pn = format!("ANON-{}", &hex::encode(&name_hash)[..12]);
    let pid_hash = hash_bytes(&format!("{}:{}:id", seed.unwrap_or(""), patient_key));
    let pid = format!("ID-{}", &hex::encode(&pid_hash)[..12]);

    let mut map: HashMap<String, String> = HashMap::new();
    map.insert(format!("PatientName:{}", pat_name), pn.clone());
    if !orig_patient_id.is_empty() {
        map.insert(format!("PatientID:{}", orig_patient_id), pid.clone());
    }

    // Collect private-group tags; if not preserving, remove them now.
    // If preserving, remove only those private attributes that are not considered safe
    // (retain numeric-like VRs and private creator IDs so retained privates remain definable).
    let mut private_tags: Vec<Tag> = Vec::new();
    for el in obj.iter() {
        let t = el.tag();
        if (t.0 & 1) == 1 {
            private_tags.push(t);
        }
    }
    if !preserve_private {
        if profile.remove_private {
            for t in &private_tags {
                let _ = obj.remove_element(*t);
            }
        }
    } else {
        for t in &private_tags {
            // Private creator IDs are in elements 0x0010..0x00FF; always keep those
            if t.1 >= 0x0010 && t.1 <= 0x00FF {
                continue;
            }
            if let Ok(el) = obj.element(*t) {
                if !vr_is_safe_private(el.vr()) {
                    let _ = obj.remove_element(*t);
                }
            } else {
                let _ = obj.remove_element(*t);
            }
        }
    }

    let _ = obj.put_str(Tag(0x0010, 0x0010), VR::PN, &pn);
    let _ = obj.put_str(Tag(0x0010, 0x0020), VR::LO, &pid);

    let clear_tags = profile.clear_tags.clone();
    let keep_tags = profile.keep_tags.clone();
    let text_vrs = if profile.text_vrs.is_empty() {
        AnonymizeProfile::default().text_vrs
    } else {
        profile.text_vrs.clone()
    };

    let defaults: Vec<(Tag, VR, String)> = vec![(Tag(0x0008,0x1010), VR::SH, "ANON".to_string())];

    if let Ok(e) = obj.element(Tag(0x0020,0x000D)) {
        if let Ok(s) = e.to_str() {
            let orig = s.to_string();
            let uid = hash_uid(&orig, seed);
            let _ = obj.put_str(Tag(0x0020,0x000D), VR::UI, &uid);
            map.insert(format!("UID:{}", orig), uid.clone());
        }
    }
    if let Ok(e) = obj.element(Tag(0x0020,0x000E)) {
        if let Ok(s) = e.to_str() {
            let orig = s.to_string();
            let uid = hash_uid(&orig, seed);
            let _ = obj.put_str(Tag(0x0020,0x000E), VR::UI, &uid);
            map.insert(format!("UID:{}", orig), uid.clone());
        }
    }
    if let Ok(e) = obj.element(Tag(0x0008,0x0018)) {
        if let Ok(s) = e.to_str() {
            let orig = s.to_string();
            let uid = hash_uid(&orig, seed);
            let _ = obj.put_str(Tag(0x0008,0x0018), VR::UI, &uid);
            map.insert(format!("UID:{}", orig), uid.clone());
        }
    }

    let date_tags = vec![Tag(0x0008,0x0020), Tag(0x0008,0x0021), Tag(0x0008,0x0022), Tag(0x0008,0x0023), Tag(0x0010,0x0030), Tag(0x0008,0x002A)];

    let vr_whitelist = keep_tags;

    for tag in &clear_tags {
        if let Ok(elem) = obj.element(*tag) {
            let vr = elem.vr();
            if vr == VR::SQ {
                let _ = obj.remove_element(*tag);
            } else {
                let _ = obj.put_str(*tag, vr, "");
            }
        }
    }

    // Remove blocked groups (overlays 60xx, annotations 0070, …) and explicit
    // remove tags from the profile.
    let mut dyn_remove: Vec<Tag> = Vec::new();
    for el in obj.iter() {
        let group = el.tag().0;
        if profile
            .remove_groups
            .iter()
            .any(|(low, high)| group >= *low && group <= *high)
        {
            dyn_remove.push(el.tag());
        }
    }
    for t in dyn_remove {
        let _ = obj.remove_element(t);
    }
    for t in &profile.remove_tags {
        let _ = obj.remove_element(*t);
    }

    for (tag, vr, val) in &defaults {
        let _ = obj.put_str(*tag, *vr, val);
    }
    if let Ok(_) = obj.element(Tag(0x0040,0xA730)) {
        let _ = obj.update_value(Tag(0x0040,0xA730), |v| {
            if let Some(items) = v.items_mut() {
                for item in items.iter_mut() {
                    process_inmem_top(item, &pat_name, preserve_private, seed, &clear_tags, &date_tags, &mut map, &text_vrs, &vr_whitelist);
                }
            }
        });
    }

    // If preserving private tags, handle MITRA private Global Patient ID at file root
    if preserve_private {
        for t in &private_tags {
            if t.0 == 0x0031 && (t.1 & 0x00FF) == 0x0020 {
                let private_tag_group = (t.1 >> 8) as u16;
                let creator_tag = Tag(0x0031, private_tag_group);
                if let Ok(creator_el) = obj.element(creator_tag) {
                    if let Ok(s) = creator_el.to_str() {
                        if s == "MITRA LINKED ATTRIBUTES 1.0" {
                            if let Ok(el) = obj.element(*t) {
                                let orig = el.to_str().ok().map(|s| s.to_string()).unwrap_or_else(|| String::new());
                                let new_uid = hash_uid(&orig, seed);
                                let _ = obj.put_str(*t, VR::LO, &new_uid);
                                map.insert(format!("UID:{}", orig), new_uid.clone());
                            }
                        }
                    }
                }
            }
        }
    }

    // `process_file` shifts DA/DT/TM values and sanitizes whitelisted descriptive
    // text fields exactly once for the top-level dataset. The extra date/time
    // loops previously here re-shifted the same tags (2x at the top level while
    // sequence items via `process_inmem_top` were shifted once), so they were
    // removed to keep every tag shifted exactly once.
    process_file(&mut obj, &pat_name, preserve_private, seed, &clear_tags, &date_tags, &mut map, &text_vrs, &vr_whitelist);

    // Indicate that the dataset has been de-identified and that re-identification is
    // not supported (irreversible anonymization).
    let _ = obj.put_str(Tag(0x0012, 0x0062), VR::CS, "YES");
    let _ = obj.put_str(Tag(0x0012, 0x0063), VR::LO, "dicor-rs: irreversible; re-identification not supported");

    // Compress pixel data to JPEG-LS lossless
    let _ = compress_to_jpegls(&mut obj);

    fs::create_dir_all(output_dir).map_err(|e| format!("mkdir failed: {}", e))?;
    let fname = input.file_name().ok_or_else(|| "invalid filename".to_string())?;
    let out_path = output_dir.join(fname);

    obj.write_to_file(&out_path).map_err(|e| format!("write failed: {}", e))?;

    if remove_original {
        let _ = fs::remove_file(input);
    }

    Ok((out_path, obj))
}

fn get_u32_tag(obj: &DefaultDicomObject, tag: Tag) -> Option<u32> {
    obj.element(tag).ok().and_then(|e| {
        e.to_int::<u32>().ok().or_else(|| {
            e.to_str().ok().and_then(|s| s.trim().parse::<u32>().ok())
        })
    })
}

/// Compress an uncompressed DICOM dataset to JPEG-LS Lossless in-place.
/// Returns Ok(true) if compression occurred, or Ok(false) if skipped.
pub fn compress_to_jpegls(obj: &mut DefaultDicomObject) -> Result<bool, String> {
    let elem = match obj.element(Tag(0x7FE0, 0x0010)) {
        Ok(e) => e,
        Err(_) => return Ok(false), // No pixel data (e.g. SR or non-image)
    };

    // If already encapsulated or compressed, skip
    if matches!(elem.value(), Value::PixelSequence(_)) {
        return Ok(false);
    }
    let ts_current = obj.meta().transfer_syntax().trim_end_matches(|c: char| c.is_whitespace() || c == '\0');
    if ts_current == "1.2.840.10008.1.2.4.80" || ts_current.starts_with("1.2.840.10008.1.2.4.") {
        return Ok(false);
    }

    let rows = get_u32_tag(obj, Tag(0x0028, 0x0010)).unwrap_or(0);
    let cols = get_u32_tag(obj, Tag(0x0028, 0x0011)).unwrap_or(0);
    if rows == 0 || cols == 0 {
        return Ok(false);
    }

    let bits_allocated = get_u32_tag(obj, Tag(0x0028, 0x0100)).unwrap_or(16) as i32;
    let bits_stored = get_u32_tag(obj, Tag(0x0028, 0x0101)).unwrap_or(bits_allocated as u32) as i32;
    let samples_per_pixel = get_u32_tag(obj, Tag(0x0028, 0x0002)).unwrap_or(1) as i32;
    if !(bits_allocated == 8 || bits_allocated == 16)
        || !(1..=bits_allocated).contains(&bits_stored)
        || !(1..=4).contains(&samples_per_pixel)
    {
        return Ok(false);
    }

    let raw_bytes = elem.to_bytes().map_err(|e| format!("failed to read pixel bytes: {}", e))?;
    let bytes_per_sample = ((bits_allocated + 7) / 8) as usize;
    let frame_size = (rows as usize)
        .checked_mul(cols as usize)
        .and_then(|v| v.checked_mul(samples_per_pixel as usize))
        .and_then(|v| v.checked_mul(bytes_per_sample))
        .unwrap_or(0);
    if frame_size == 0 || raw_bytes.len() < frame_size {
        return Ok(false);
    }

    let frame_info = FrameInfo {
        width: cols,
        height: rows,
        bits_per_sample: bits_stored,
        component_count: samples_per_pixel,
    };

    let mut charls = CharLS::default();
    let mut fragments = Vec::new();

    for chunk in raw_bytes.chunks_exact(frame_size) {
        let encoded = charls.encode(frame_info.clone(), 0, chunk)
            .map_err(|e| format!("JPEG-LS encode failed: {:?}", e))?;
        fragments.push(Fragments::new(encoded, 0));
    }

    if fragments.is_empty() {
        return Ok(false);
    }

    let seq: PixelFragmentSequence<InMemFragment> = fragments.into();
    let pixel_elem: InMemElement = DataElement::new(Tag(0x7FE0, 0x0010), VR::OB, Value::PixelSequence(seq));
    obj.put(pixel_elem);

    obj.meta_mut().transfer_syntax = "1.2.840.10008.1.2.4.80".to_string();
    let _ = obj.put_str(Tag(0x0002, 0x0010), VR::UI, "1.2.840.10008.1.2.4.80");

    Ok(true)
}
