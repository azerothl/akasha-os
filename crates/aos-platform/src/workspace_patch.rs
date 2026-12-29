//! Multi-file host workspace patch + undo (Preview 0.19 / #247 DA.3).

use crate::storage::StorageFs;
use crate::workspace::WorkspaceBindManager;
use aos_proto::workspace::{
    fs_write_cap, looks_like_host_vfs_path, workspace_id_from_vfs_path, FsApplyPatchRequest,
    FsApplyPatchResponse, FsUndoPatchRequest, FsUndoPatchResponse, APPLY_PATCH_MAX_FILES,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UndoFileSnapshot {
    vfs_path: String,
    host_path: String,
    /// Previous content; `None` means the file did not exist (delete on undo).
    previous: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UndoGroup {
    id: String,
    actor: String,
    files: Vec<UndoFileSnapshot>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct UndoStore {
    groups: Vec<UndoGroup>,
}

pub struct WorkspacePatchManager {
    store_path: PathBuf,
    store: UndoStore,
}

impl WorkspacePatchManager {
    pub fn open(sessions_root: impl Into<PathBuf>) -> Result<Self, String> {
        let sessions_root = sessions_root.into();
        fs::create_dir_all(&sessions_root).map_err(|e| e.to_string())?;
        let store_path = sessions_root.join("workspace-patch-undo.json");
        let store = match fs::read_to_string(&store_path) {
            Ok(raw) => serde_json::from_str(&raw).unwrap_or_default(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => UndoStore::default(),
            Err(e) => return Err(e.to_string()),
        };
        Ok(Self { store_path, store })
    }

    fn save(&self) -> Result<(), String> {
        let raw = serde_json::to_string_pretty(&self.store).map_err(|e| e.to_string())?;
        fs::write(&self.store_path, raw).map_err(|e| e.to_string())
    }

    pub fn apply(
        &mut self,
        binds: &WorkspaceBindManager,
        req: &FsApplyPatchRequest,
    ) -> FsApplyPatchResponse {
        if req.hunks.is_empty() {
            return FsApplyPatchResponse {
                ok: false,
                applied: vec![],
                undo_group_id: None,
                message: Some("aucun hunk".into()),
            };
        }
        if req.hunks.len() > APPLY_PATCH_MAX_FILES {
            return FsApplyPatchResponse {
                ok: false,
                applied: vec![],
                undo_group_id: None,
                message: Some(format!(
                    "trop de fichiers (max {APPLY_PATCH_MAX_FILES})"
                )),
            };
        }

        let mut planned: Vec<(String, PathBuf, String, Option<String>)> = Vec::new();
        // (vfs, host, new_content, previous)

        for hunk in &req.hunks {
            if !looks_like_host_vfs_path(&hunk.path) {
                return FsApplyPatchResponse {
                    ok: false,
                    applied: vec![],
                    undo_group_id: None,
                    message: Some(format!("chemin VFS invalide: {}", hunk.path)),
                };
            }
            let id = match workspace_id_from_vfs_path(&hunk.path) {
                Some(id) => id,
                None => {
                    return FsApplyPatchResponse {
                        ok: false,
                        applied: vec![],
                        undo_group_id: None,
                        message: Some(format!("workspace id manquant: {}", hunk.path)),
                    };
                }
            };
            if StorageFs::check_cap(&req.caps, "fs.write", &hunk.path).is_err() {
                return FsApplyPatchResponse {
                    ok: false,
                    applied: vec![],
                    undo_group_id: None,
                    message: Some(format!(
                        "permission refusée: {} requis",
                        fs_write_cap(&id)
                    )),
                };
            }
            let host = match binds.resolve_vfs_to_host(&hunk.path) {
                Some(p) => p,
                None => {
                    return FsApplyPatchResponse {
                        ok: false,
                        applied: vec![],
                        undo_group_id: None,
                        message: Some(format!("workspace non lié pour {}", hunk.path)),
                    };
                }
            };

            let previous = if host.exists() {
                match fs::read_to_string(&host) {
                    Ok(s) => Some(s),
                    Err(e) => {
                        return FsApplyPatchResponse {
                            ok: false,
                            applied: vec![],
                            undo_group_id: None,
                            message: Some(format!("lecture {}: {e}", host.display())),
                        };
                    }
                }
            } else {
                None
            };

            let new_content = if hunk.replace_all {
                hunk.diff.clone()
            } else {
                match apply_unified_diff(previous.as_deref().unwrap_or(""), &hunk.diff) {
                    Ok(s) => s,
                    Err(e) => {
                        return FsApplyPatchResponse {
                            ok: false,
                            applied: vec![],
                            undo_group_id: None,
                            message: Some(format!("diff {}: {e}", hunk.path)),
                        };
                    }
                }
            };
            planned.push((hunk.path.clone(), host, new_content, previous));
        }

        let group_id = req
            .undo_group_id
            .clone()
            .unwrap_or_else(new_undo_group_id);
        let mut snapshots = Vec::new();
        let mut applied = Vec::new();

        for (vfs, host, content, previous) in planned {
            if let Some(parent) = host.parent() {
                if let Err(e) = fs::create_dir_all(parent) {
                    return FsApplyPatchResponse {
                        ok: false,
                        applied,
                        undo_group_id: None,
                        message: Some(format!("mkdir {}: {e}", parent.display())),
                    };
                }
            }
            if let Err(e) = fs::write(&host, &content) {
                return FsApplyPatchResponse {
                    ok: false,
                    applied,
                    undo_group_id: None,
                    message: Some(format!("écriture {}: {e}", host.display())),
                };
            }
            snapshots.push(UndoFileSnapshot {
                vfs_path: vfs.clone(),
                host_path: host.to_string_lossy().into(),
                previous,
            });
            applied.push(vfs);
        }

        self.store.groups.retain(|g| g.id != group_id);
        self.store.groups.push(UndoGroup {
            id: group_id.clone(),
            actor: req.actor.clone(),
            files: snapshots,
        });
        // Keep last 32 groups.
        if self.store.groups.len() > 32 {
            let drop_n = self.store.groups.len() - 32;
            self.store.groups.drain(0..drop_n);
        }
        if let Err(e) = self.save() {
            return FsApplyPatchResponse {
                ok: false,
                applied,
                undo_group_id: Some(group_id),
                message: Some(format!("patch écrit mais undo store: {e}")),
            };
        }

        FsApplyPatchResponse {
            ok: true,
            applied,
            undo_group_id: Some(group_id),
            message: None,
        }
    }

    pub fn undo(&mut self, req: &FsUndoPatchRequest) -> FsUndoPatchResponse {
        let Some(pos) = self.store.groups.iter().position(|g| g.id == req.undo_group_id) else {
            return FsUndoPatchResponse {
                ok: false,
                restored: vec![],
                message: Some(format!("undo group inconnu: {}", req.undo_group_id)),
            };
        };
        let mut group = self.store.groups.remove(pos);
        let mut restored = Vec::new();
        while let Some(file) = group.files.pop() {
            if StorageFs::check_cap(&req.caps, "fs.write", &file.vfs_path).is_err() {
                let denied = file.vfs_path.clone();
                group.files.push(file);
                self.store.groups.push(group);
                let _ = self.save();
                return FsUndoPatchResponse {
                    ok: false,
                    restored,
                    message: Some(format!("permission refusée pour {denied}")),
                };
            }
            let host = PathBuf::from(&file.host_path);
            match &file.previous {
                Some(content) => {
                    if let Some(parent) = host.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    if let Err(e) = fs::write(&host, content) {
                        return FsUndoPatchResponse {
                            ok: false,
                            restored,
                            message: Some(format!("restauration {}: {e}", host.display())),
                        };
                    }
                }
                None => {
                    if host.exists() {
                        if let Err(e) = fs::remove_file(&host) {
                            return FsUndoPatchResponse {
                                ok: false,
                                restored,
                                message: Some(format!("suppression {}: {e}", host.display())),
                            };
                        }
                    }
                }
            }
            restored.push(file.vfs_path);
        }
        let _ = self.save();
        FsUndoPatchResponse {
            ok: true,
            restored,
            message: None,
        }
    }
}

fn new_undo_group_id() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("undo-{ms}-{}", std::process::id())
}

/// Apply one file's unified diff. Full replacements require explicit replace_all.
pub fn apply_unified_diff(original: &str, diff: &str) -> Result<String, String> {
    let source: Vec<_> = original.split_inclusive('\n').collect();
    let newline = if source.first().is_some_and(|s| s.ends_with("\r\n")) {
        "\r\n"
    } else {
        "\n"
    };
    let mut lines = diff.lines().peekable();
    lines.next_if(|s| s.starts_with("diff --git "));
    lines.next_if(|s| s.starts_with("index "));
    if lines.next_if(|s| s.starts_with("--- ")).is_some() {
        lines
            .next_if(|s| s.starts_with("+++ "))
            .ok_or("en-tête de fichier incomplet")?;
    }

    let mut out: Vec<(&str, &str)> = Vec::new();
    let mut cursor = 0;
    let mut changed = false;
    while let Some(header) = lines.next() {
        let ((start, removed), (target, added)) =
            parse_hunk_header(header).ok_or("en-tête de diff invalide")?;
        let gap = source
            .get(cursor..start)
            .ok_or("position de diff invalide")?;
        out.extend(gap.iter().map(|&s| (s, "")));
        cursor = start;
        if out.len() != target {
            return Err("position cible incohérente".into());
        }

        let mut edited = false;
        while cursor - start < removed || out.len() - target < added {
            let line = lines.next().ok_or("diff tronqué")?;
            let no_eol = lines.next_if_eq(&"\\ No newline at end of file").is_some();
            if let Some(text) = line.strip_prefix('+') {
                out.push((text, if no_eol { "" } else { newline }));
                edited = true;
            } else if let Some(text) = line.strip_prefix(['-', ' ']) {
                let current = source
                    .get(cursor)
                    .ok_or("diff au-delà de la fin du fichier")?;
                let body = current
                    .strip_suffix("\r\n")
                    .or_else(|| current.strip_suffix('\n'))
                    .unwrap_or(current);
                if body != text || (no_eol && current.ends_with('\n')) {
                    return Err(format!("contenu différent ligne {}", cursor + 1));
                }
                if line.starts_with(' ') {
                    out.push((current, ""));
                } else {
                    edited = true;
                }
                cursor += 1;
            } else {
                return Err("ligne de diff invalide".into());
            }
            if cursor - start > removed || out.len() - target > added {
                return Err("nombre de lignes incohérent".into());
            }
        }
        if !edited {
            return Err("bloc sans modification".into());
        }
        changed = true;
    }
    if !changed {
        return Err("diff sans bloc de modification".into());
    }
    out.extend(source[cursor..].iter().map(|&s| (s, "")));
    if out
        .iter()
        .rev()
        .skip(1)
        .any(|(s, end)| end.is_empty() && !s.ends_with('\n'))
    {
        return Err("fin de ligne manquante avant la fin du fichier".into());
    }
    Ok(out.into_iter().flat_map(|(s, end)| [s, end]).collect())
}

type HunkRange = (usize, usize);

fn parse_hunk_header(header: &str) -> Option<(HunkRange, HunkRange)> {
    fn range(s: &str) -> Option<HunkRange> {
        let (start, count) = s.split_once(',').unwrap_or((s, "1"));
        if !start
            .bytes()
            .chain(count.bytes())
            .all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let start = start.parse::<usize>().ok()?;
        let count = count.parse().ok()?;
        // A zero-length range names the line just before the insertion.
        Some((
            if count == 0 {
                start
            } else {
                start.checked_sub(1)?
            },
            count,
        ))
    }
    let (ranges, _) = header.strip_prefix("@@ -")?.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    Some((range(old)?, range(new)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::WorkspaceBindManager;
    use aos_proto::workspace::{fs_caps, FsApplyPatchRequest, FsPatchHunk, FsUndoPatchRequest};

    fn temp_root(label: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "aos-patch-{}-{}-{}",
            label,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        p
    }

    #[test]
    fn replace_all_and_undo() {
        let root = temp_root("repl");
        let proj = root.join("proj");
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join("a.txt"), "old\n").unwrap();
        let sessions = root.join("sessions");
        let mut binds = WorkspaceBindManager::open(&sessions).unwrap();
        let info = binds
            .bind(proj.to_str().unwrap(), Some("patch-ws"), "agent:t")
            .unwrap();
        let mut patches = WorkspacePatchManager::open(&sessions).unwrap();
        let vfs = format!("{}/a.txt", info.vfs_root);
        let resp = patches.apply(
            &binds,
            &FsApplyPatchRequest {
                hunks: vec![FsPatchHunk {
                    path: vfs.clone(),
                    diff: "new\n".into(),
                    replace_all: true,
                }],
                actor: "agent:t".into(),
                caps: fs_caps(&info.workspace_id),
                trace_id: "t".into(),
                undo_group_id: None,
            },
        );
        assert!(resp.ok, "{:?}", resp.message);
        assert_eq!(fs::read_to_string(proj.join("a.txt")).unwrap(), "new\n");
        let undo = patches.undo(&FsUndoPatchRequest {
            undo_group_id: resp.undo_group_id.unwrap(),
            actor: "agent:t".into(),
            caps: fs_caps(&info.workspace_id),
            trace_id: "t".into(),
        });
        assert!(undo.ok, "{:?}", undo.message);
        assert_eq!(fs::read_to_string(proj.join("a.txt")).unwrap(), "old\n");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unified_diff_context() {
        let orig = "a\nb\nc\n";
        let diff = "@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n";
        let out = apply_unified_diff(orig, diff).unwrap();
        assert_eq!(out, "a\nB\nc\n");
    }

    #[test]
    fn rejects_invalid_or_stale_diffs() {
        for diff in [
            "whole new content",
            "--- a/f\n+++ b/f\n",
            "@@ -oops +1 @@\n-a\n+A",
            "@@ -1 +1 @@\n-stale\n+A",
            "@@ -1 +1 @@\n-a",
            "@@ -1 +1 @@\n-a\n+A\n+extra",
            "@@ -1 +2 @@\n-a\n+A",
            "@@ -4,0 +5 @@\n+extra",
            "@@ -1 +1 @@\n-a\n+A\n@@ -1 +1 @@\n-a\n+B",
            "@@ -1 +1 @@\n-a\n+A\n\\ No newline at end of file",
            "@@ -1 +1 @@\n-a\n\\ No newline at end of file\n+A",
        ] {
            assert!(apply_unified_diff("a\nb\n", diff).is_err(), "{diff}");
        }
    }

    #[test]
    fn handles_ranges_line_endings_and_header_like_content() {
        let diff = "diff --git a/f b/f\nindex 000..111 100644\n--- a/f\n+++ b/f\n\
                    @@ -1,0 +2 @@\n+insert\n@@ -3 +4 @@ section\n--- removed\n+++ added\n";
        let result = apply_unified_diff("a\r\nb\r\n-- removed\r\nlast", diff).unwrap();
        assert_eq!(result, "a\r\ninsert\r\nb\r\n++ added\r\nlast");
        let diff = "@@ -0,0 +1 @@\n+only\n\\ No newline at end of file";
        assert_eq!(apply_unified_diff("", diff).unwrap(), "only");
        let diff = "@@ -1 +0,0 @@\n-only\n\\ No newline at end of file";
        assert_eq!(apply_unified_diff("only", diff).unwrap(), "");
    }

    #[test]
    fn stale_second_file_aborts_before_any_write() {
        let root = temp_root("stale");
        let proj = root.join("proj");
        fs::create_dir_all(&proj).unwrap();
        for path in ["a", "b"] {
            fs::write(proj.join(path), "old\n").unwrap();
        }
        let sessions = root.join("sessions");
        let mut binds = WorkspaceBindManager::open(&sessions).unwrap();
        let info = binds
            .bind(proj.to_str().unwrap(), Some("patch-ws"), "agent:t")
            .unwrap();
        let mut patches = WorkspacePatchManager::open(&sessions).unwrap();
        let resp = patches.apply(
            &binds,
            &FsApplyPatchRequest {
                hunks: [("a", "old"), ("b", "stale")]
                    .into_iter()
                    .map(|(name, before)| FsPatchHunk {
                        path: format!("{}/{name}", info.vfs_root),
                        diff: format!("@@ -1 +1 @@\n-{before}\n+new\n"),
                        replace_all: false,
                    })
                    .collect(),
                actor: "agent:t".into(),
                caps: fs_caps(&info.workspace_id),
                trace_id: "t".into(),
                undo_group_id: None,
            },
        );
        assert!(!resp.ok && resp.applied.is_empty() && resp.undo_group_id.is_none());
        for path in ["a", "b"] {
            assert_eq!(fs::read_to_string(proj.join(path)).unwrap(), "old\n");
        }
        let _ = fs::remove_dir_all(&root);
    }
}
