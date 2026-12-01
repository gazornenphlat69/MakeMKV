//! Finds the titles on a DVD or Blu-ray folder: Blu-ray playlists and DVD programs.

use crate::logic::{self, Segment};
use crate::{drives, ifo};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One title found on a disc, before it gets its number.
pub struct FoundTitle {
    pub name: String,
    /// Pieces played in order.
    pub sources: Vec<Segment>,
    /// Known from the disc's own index. Titles without it are measured with ffprobe.
    pub duration_secs: Option<f64>,
}

/// What a disc layout gave: the disc's name, its titles, and notes worth showing
/// (for example, a menu file that gave no programs).
pub struct Found {
    pub disc_name: Option<String>,
    pub titles: Vec<FoundTitle>,
    pub notes: Vec<String>,
}

/// Titles for a DVD or Blu-ray layout. None when the folder has neither, or has no usable titles.
pub fn find_disc_titles(folder: &Path) -> Option<Found> {
    let name = disc_name(folder);
    if let Some(bdmv) = blu_ray_root(folder) {
        let mut notes = Vec::new();
        if let Some(titles) = blu_ray_titles(&bdmv, name.as_deref(), &mut notes) {
            return Some(Found {
                disc_name: name,
                titles,
                notes,
            });
        }
    }
    let video_ts = dvd_root(folder)?;
    let (titles, notes) = dvd_titles(&video_ts, name.as_deref());
    (!titles.is_empty()).then_some(Found {
        disc_name: name,
        titles,
        notes,
    })
}

/// The disc's own name: the Blu-ray title from META/DL/bdmt_eng.xml, else the volume label.
fn disc_name(folder: &Path) -> Option<String> {
    let root = if folder
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("BDMV"))
    {
        folder.parent()
    } else {
        Some(folder)
    };
    if let Some(root) = root
        && let Ok(xml) = std::fs::read_to_string(root.join("META").join("DL").join("bdmt_eng.xml"))
        && let Some(name) = xml_tag(&xml, "di:name")
    {
        return Some(name);
    }
    drives::volume_label(folder)
}

/// The text inside the first `<tag>...</tag>` pair, or None when it is missing or empty.
fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = start + xml[start..].find(&close)?;
    let text = xml[start..end].trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// "Disc · Part", or just "Part" when the disc has no name.
fn with_disc(disc: Option<&str>, part: String) -> String {
    match disc {
        Some(d) => format!("{d} · {part}"),
        None => part,
    }
}

/// The BDMV folder, whether the user picked the disc root or the BDMV folder itself.
fn blu_ray_root(folder: &Path) -> Option<PathBuf> {
    let bdmv = if folder.join("BDMV").is_dir() {
        folder.join("BDMV")
    } else {
        folder.to_path_buf()
    };
    bdmv.join("PLAYLIST").is_dir().then_some(bdmv)
}

/// One title per playlist. Playlists that cannot be read, whose clips are missing, or that repeat
/// an earlier playlist are left out, and each one gets a note.
/// A playlist with one clip keeps the clip's in and out points. Longer playlists still play each clip whole.
fn blu_ray_titles(
    bdmv: &Path,
    disc: Option<&str>,
    notes: &mut Vec<String>,
) -> Option<Vec<FoundTitle>> {
    let entries = std::fs::read_dir(bdmv.join("PLAYLIST")).ok()?;
    let mut lists: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mpls"))
        })
        .collect();
    lists.sort();

    let mut seen: Vec<Vec<Segment>> = Vec::new();
    let mut titles = Vec::new();
    for list in lists {
        let file = list
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Ok(bytes) = std::fs::read(&list) else {
            notes.push(format!(
                "{file}: the playlist could not be read, so it was left out"
            ));
            continue;
        };
        let Some(items) = logic::parse_mpls(&bytes) else {
            notes.push(format!(
                "{file}: the playlist could not be read, so it was left out"
            ));
            continue;
        };
        if items.is_empty() {
            notes.push(format!(
                "{file}: the playlist has no clips, so it was left out"
            ));
            continue;
        }
        let sources: Vec<Segment> = items
            .iter()
            .map(|i| {
                let mut seg = Segment::whole(bdmv.join("STREAM").join(format!("{}.m2ts", i.clip)));
                if items.len() == 1 {
                    let (start, end) = (
                        logic::ticks_to_secs(i.in_time),
                        logic::ticks_to_secs(i.out_time),
                    );
                    if end > start {
                        seg.cut = Some((start, end));
                    }
                }
                seg
            })
            .collect();
        if sources.iter().any(|s| !s.path.is_file()) {
            notes.push(format!(
                "{file}: a clip it plays is missing from STREAM, so it was left out"
            ));
            continue;
        }
        if seen.contains(&sources) {
            notes.push(format!(
                "{file}: it plays the same clips as an earlier playlist, so it was left out"
            ));
            continue;
        }
        let duration: f64 = items
            .iter()
            .map(|i| logic::ticks_to_secs(i.out_time.saturating_sub(i.in_time)))
            .sum();
        let stem = list
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        seen.push(sources.clone());
        titles.push(FoundTitle {
            name: with_disc(disc, format!("Playlist {stem}")),
            sources,
            duration_secs: Some(duration),
        });
    }
    (!titles.is_empty()).then_some(titles)
}

/// The copy protection a disc layout carries, if any. The protection folders sit at the disc
/// root, so when the user picked the BDMV or VIDEO_TS folder the root is checked too.
pub fn protection(folder: &Path) -> Option<&'static str> {
    let mut roots = vec![folder.to_path_buf()];
    let is_disc_subfolder = folder
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("BDMV") || n.eq_ignore_ascii_case("VIDEO_TS"));
    if is_disc_subfolder && let Some(parent) = folder.parent() {
        roots.push(parent.to_path_buf());
    }
    for root in &roots {
        if root.join("AACS").is_dir() {
            return Some("AACS");
        }
        if root.join("BDMV").join("BDSVM").is_dir() {
            return Some("BD+");
        }
    }
    // The user picked the BDMV folder itself, so its own BDSVM folder is the BD+ marker.
    if folder.join("BDSVM").is_dir() {
        return Some("BD+");
    }
    None
}

/// The VIDEO_TS folder, whether the user picked the disc root or the folder itself.
fn dvd_root(folder: &Path) -> Option<PathBuf> {
    if folder.join("VIDEO_TS").is_dir() {
        Some(folder.join("VIDEO_TS"))
    } else if folder
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("VIDEO_TS"))
    {
        Some(folder.to_path_buf())
    } else {
        None
    }
}

/// DVD titles, per title set. Each title set's VOB parts are read through its IFO menu, so each
/// program (title) becomes its own title. Without a usable IFO, the whole title set is one title.
fn dvd_titles(video_ts: &Path, disc: Option<&str>) -> (Vec<FoundTitle>, Vec<String>) {
    let Ok(entries) = std::fs::read_dir(video_ts) else {
        return (Vec::new(), Vec::new());
    };
    let mut parts: BTreeMap<u32, Vec<(u32, PathBuf)>> = BTreeMap::new();
    let mut menus: BTreeMap<u32, PathBuf> = BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some((set, part)) = logic::parse_vob_name(&name) {
            // Part 0 is the menu of the set, so only parts 1 and up are titles.
            if part >= 1 {
                parts.entry(set).or_default().push((part, entry.path()));
            }
        } else if let Some(set) = logic::parse_ifo_name(&name) {
            menus.insert(set, entry.path());
        }
    }

    let mut titles = Vec::new();
    let mut notes = Vec::new();
    for (set, mut list) in parts {
        list.sort();
        let files: Vec<(PathBuf, u64)> = list
            .into_iter()
            .map(|(_, path)| {
                let len = logic::file_len(&path);
                (path, len)
            })
            .collect();
        let programs = menus
            .get(&set)
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| ifo::parse_vts_programs(&bytes));
        match programs {
            Some(programs) if !programs.is_empty() => {
                let mut seen: Vec<Vec<Segment>> = Vec::new();
                let mut short = false;
                for (n, program) in programs.iter().enumerate() {
                    let (sources, past_end) = cell_segments(&files, &program.cells);
                    short |= past_end;
                    if sources.is_empty() || seen.contains(&sources) {
                        continue;
                    }
                    seen.push(sources.clone());
                    titles.push(FoundTitle {
                        name: with_disc(disc, format!("Title set {set:02} · Program {}", n + 1)),
                        sources,
                        duration_secs: Some(program.duration_secs),
                    });
                }
                if short {
                    notes.push(format!(
                        "Title set {set:02} has cells that run past its VOB files, so its titles may be short."
                    ));
                }
            }
            _ => {
                // A menu file was there but gave no programs: say so, instead of
                // silently treating the whole set as one title.
                if menus.contains_key(&set) {
                    notes.push(format!(
                        "Title set {set:02}: its menu file gave no programs, so the whole set is one title."
                    ));
                }
                titles.push(FoundTitle {
                    name: with_disc(disc, format!("Title set {set:02}")),
                    sources: files
                        .iter()
                        .map(|(path, len)| Segment {
                            path: path.clone(),
                            offset: 0,
                            len: *len,
                            cut: None,
                        })
                        .collect(),
                    duration_secs: None,
                })
            }
        }
    }
    (titles, notes)
}

/// Byte pieces of the VOB parts that hold the given sector ranges. The parts are one address space.
/// The parts of each cell that lie in the VOB files. The flag is true when a cell runs past
/// the end of the files, so the title is shorter than the IFO says.
fn cell_segments(files: &[(PathBuf, u64)], cells: &[(u32, u32)]) -> (Vec<Segment>, bool) {
    const SECTOR: u64 = 2048;
    let total: u64 = files.iter().map(|(_, size)| size).sum();
    let mut out = Vec::new();
    let mut past_end = false;
    for &(first, end) in cells {
        let (start, stop) = (u64::from(first) * SECTOR, u64::from(end) * SECTOR);
        past_end |= stop > total;
        let mut base = 0u64;
        for (path, size) in files {
            let (lo, hi) = (base, base + size);
            base = hi;
            let (from, to) = (start.max(lo), stop.min(hi));
            if from < to {
                out.push(Segment {
                    path: path.clone(),
                    offset: from - lo,
                    len: to - from,
                    cut: None,
                });
            }
        }
    }
    (out, past_end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mkv_disc_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn mpls(clip: &str, out_ticks: u32) -> Vec<u8> {
        mpls_in(clip, 0, out_ticks)
    }

    fn mpls_in(clip: &str, in_ticks: u32, out_ticks: u32) -> Vec<u8> {
        let mut b = b"MPLS0200".to_vec();
        b.extend_from_slice(&20u32.to_be_bytes());
        b.resize(20, 0);
        b.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1, 0, 0]);
        b.extend_from_slice(&20u16.to_be_bytes());
        b.extend_from_slice(clip.as_bytes());
        b.extend_from_slice(b"M2TS");
        b.extend_from_slice(&[0, 0, 0]);
        b.extend_from_slice(&in_ticks.to_be_bytes());
        b.extend_from_slice(&out_ticks.to_be_bytes());
        b
    }

    #[test]
    fn blu_ray_single_clip_keeps_in_and_out_points() {
        let root = temp("bd_cut");
        std::fs::create_dir_all(root.join("BDMV/PLAYLIST")).unwrap();
        std::fs::create_dir_all(root.join("BDMV/STREAM")).unwrap();
        std::fs::write(
            root.join("BDMV/PLAYLIST/00801.mpls"),
            mpls_in("00002", 45_000 * 10, 45_000 * 40),
        )
        .unwrap();
        std::fs::write(root.join("BDMV/STREAM/00002.m2ts"), vec![0u8; 10]).unwrap();
        let found = find_disc_titles(&root).unwrap();
        assert_eq!(found.titles[0].duration_secs, Some(30.0));
        assert_eq!(found.titles[0].sources[0].cut, Some((10.0, 40.0)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn blu_ray_playlist_with_missing_clip_leaves_a_note() {
        let root = temp("bd_missing");
        std::fs::create_dir_all(root.join("BDMV/PLAYLIST")).unwrap();
        std::fs::create_dir_all(root.join("BDMV/STREAM")).unwrap();
        std::fs::write(
            root.join("BDMV/PLAYLIST/00803.mpls"),
            mpls("00009", 45_000 * 60),
        )
        .unwrap();
        let found = find_disc_titles(&root);
        assert!(found.is_none());
        std::fs::write(
            root.join("BDMV/PLAYLIST/00800.mpls"),
            mpls("00001", 45_000 * 60),
        )
        .unwrap();
        std::fs::write(root.join("BDMV/STREAM/00001.m2ts"), vec![0u8; 10]).unwrap();
        let found = find_disc_titles(&root).unwrap();
        assert_eq!(found.titles.len(), 1);
        assert_eq!(found.notes.len(), 1);
        assert!(found.notes[0].starts_with("00803.mpls"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn protection_is_found_from_the_disc_root_or_its_bdmv_folder() {
        let root = temp("protect");
        std::fs::create_dir_all(root.join("BDMV/STREAM")).unwrap();
        assert_eq!(protection(&root), None);
        assert_eq!(protection(&root.join("BDMV")), None);
        std::fs::create_dir_all(root.join("AACS")).unwrap();
        assert_eq!(protection(&root.join("BDMV")), Some("AACS"));
        assert_eq!(protection(&root), Some("AACS"));
        let _ = std::fs::remove_dir_all(&root);

        let bdplus = temp("protect_bdplus");
        std::fs::create_dir_all(bdplus.join("BDMV/BDSVM")).unwrap();
        assert_eq!(protection(&bdplus), Some("BD+"));
        assert_eq!(protection(&bdplus.join("BDMV")), Some("BD+"));
        let _ = std::fs::remove_dir_all(&bdplus);
    }

    #[test]
    fn cells_past_the_vob_files_are_flagged() {
        let files = vec![(PathBuf::from("VTS_01_1.VOB"), 10 * 2048u64)];
        assert!(!cell_segments(&files, &[(0, 5)]).1);
        assert!(cell_segments(&files, &[(0, 20)]).1);
    }

    #[test]
    fn blu_ray_playlist_becomes_one_title() {
        let root = temp("bd");
        std::fs::create_dir_all(root.join("BDMV/PLAYLIST")).unwrap();
        std::fs::create_dir_all(root.join("BDMV/STREAM")).unwrap();
        std::fs::write(
            root.join("BDMV/PLAYLIST/00800.mpls"),
            mpls("00001", 45_000 * 90),
        )
        .unwrap();
        std::fs::write(root.join("BDMV/STREAM/00001.m2ts"), vec![0u8; 10]).unwrap();
        let found = find_disc_titles(&root).unwrap();
        assert_eq!(found.titles.len(), 1);
        // The name may start with a disc name taken from the volume, so only the end is fixed.
        assert!(found.titles[0].name.ends_with("Playlist 00800"));
        assert_eq!(found.titles[0].duration_secs, Some(90.0));
        assert_eq!(found.titles[0].sources.len(), 1);
        assert_eq!(found.titles[0].sources[0].len, 10);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dvd_programs_map_to_their_sectors() {
        let root = temp("dvd");
        let video_ts = root.join("VIDEO_TS");
        std::fs::create_dir_all(&video_ts).unwrap();
        // Two VOB parts: 150 sectors and 100 sectors, read as one address space.
        std::fs::write(video_ts.join("VTS_01_1.VOB"), vec![0u8; 150 * 2048]).unwrap();
        std::fs::write(video_ts.join("VTS_01_2.VOB"), vec![0u8; 100 * 2048]).unwrap();
        std::fs::write(
            video_ts.join("VTS_01_0.IFO"),
            ifo::synthetic_ifo([0x00, 0x01, 0x30, 0x65], &[(0, 100), (100, 200)]),
        )
        .unwrap();

        let found = find_disc_titles(&root).unwrap();
        assert_eq!(found.titles.len(), 1);
        // The one program has two cells: sectors 0..100 (all in part 1), then 100..200, which
        // is sectors 100..150 of part 1 followed by sectors 0..50 of part 2.
        let title = &found.titles[0];
        assert!(title.name.ends_with("Program 1"));
        assert_eq!(title.duration_secs, Some(91.0));
        assert_eq!(title.sources.len(), 3);
        assert_eq!(title.sources[0].offset, 0);
        assert_eq!(title.sources[0].len, 100 * 2048);
        assert!(title.sources[0].path.ends_with("VTS_01_1.VOB"));
        assert!(title.sources[2].path.ends_with("VTS_01_2.VOB"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dvd_cell_across_parts_is_split() {
        let files = vec![
            (PathBuf::from("a"), 150 * 2048u64),
            (PathBuf::from("b"), 100 * 2048u64),
        ];
        let (segs, _) = cell_segments(&files, &[(100, 200)]);
        assert_eq!(segs.len(), 2);
        assert_eq!(
            (segs[0].path.as_path(), segs[0].offset, segs[0].len),
            (Path::new("a"), 100 * 2048, 50 * 2048)
        );
        assert_eq!(
            (segs[1].path.as_path(), segs[1].offset, segs[1].len),
            (Path::new("b"), 0, 50 * 2048)
        );
    }

    #[test]
    fn dvd_without_menu_is_one_title_per_set() {
        let root = temp("dvd_nomenu");
        let video_ts = root.join("VIDEO_TS");
        std::fs::create_dir_all(&video_ts).unwrap();
        for name in [
            "VIDEO_TS.VOB",
            "VTS_01_0.VOB",
            "VTS_01_2.VOB",
            "VTS_01_1.VOB",
        ] {
            std::fs::write(video_ts.join(name), b"x").unwrap();
        }
        let found = find_disc_titles(&root).unwrap();
        assert_eq!(found.titles.len(), 1);
        assert_eq!(found.titles[0].sources.len(), 2);
        assert!(found.titles[0].sources[0].path.ends_with("VTS_01_1.VOB"));
        assert_eq!(found.titles[0].duration_secs, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plain_folder_is_not_a_disc() {
        let root = temp("plain");
        std::fs::create_dir_all(&root).unwrap();
        assert!(find_disc_titles(&root).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn disc_name_comes_from_bluray_xml() {
        let xml = "<disclib><di:name>  Blue Movie  </di:name></disclib>";
        assert_eq!(xml_tag(xml, "di:name"), Some("Blue Movie".to_string()));
        assert_eq!(xml_tag("<di:name></di:name>", "di:name"), None);
        assert_eq!(xml_tag("nothing here", "di:name"), None);
    }
}
