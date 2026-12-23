//! Обновление модпака на месте. Новая версия целиком собирается в отдельной папке, и только
//! потом её файлы переносятся в игру: сбой загрузки не трогает сборку вовсе, а сбой переноса
//! откатывается по журналу.
//!
//! Чужим считается только то, что поставил сам модпак и игрок не менял. Моды игрока остаются
//! как есть; если модпак несёт тот же мод, копия модпака ставится выключенной. Моды модпака,
//! которые игрок выключил или удалил, сами не включаются.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use super::safe_join;
use crate::content::{self, sha1_file, ContentKind};
use crate::error::Result;
use crate::paths::Paths;

const DISABLED: &str = ".disabled";

/// Личные настройки игрока: модпак может их принести, но существующие не перезаписывает.
const PERSONAL: &[&str] = &["options.txt", "optionsof.txt", "optionsshaders.txt", "servers.dat"];

/// Что поставил модпак: путь → SHA1. Пустой SHA1 — неизвестен (список записал старый Shard)
/// или файл ещё не скачан (ручная загрузка с CurseForge).
pub(super) type PackFiles = BTreeMap<String, String>;

fn list_path(paths: &Paths, id: &str) -> Result<PathBuf> {
    Ok(paths.instance_dir(id)?.join(super::PACK_FILES))
}

pub(super) fn save_list(paths: &Paths, id: &str, files: &PackFiles) -> Result<()> {
    std::fs::write(list_path(paths, id)?, serde_json::to_vec(files)?)?;
    Ok(())
}

/// None — списка нет или он испорчен. Раньше список был просто массивом путей, без хешей.
pub(super) fn load_list(paths: &Paths, id: &str) -> Option<PackFiles> {
    let bytes = std::fs::read(list_path(paths, id).ok()?).ok()?;
    serde_json::from_slice::<PackFiles>(&bytes).ok().or_else(|| {
        let old: Vec<String> = serde_json::from_slice(&bytes).ok()?;
        Some(old.into_iter().map(|path| (path, String::new())).collect())
    })
}

/// Хеши поставленных файлов.
pub(super) fn hash_files(dir: &Path, files: &[String]) -> PackFiles {
    files
        .iter()
        .map(|rel| {
            let sha1 = safe_join(dir, rel).ok().and_then(|p| sha1_file(&p).ok()).unwrap_or_default();
            (rel.clone(), sha1)
        })
        .collect()
}

/// Файлы модов, ресурспаков, шейдеров и датапаков — их нельзя «слить», можно только заменить.
fn content_kind(rel: &str) -> Option<ContentKind> {
    let (folder, rest) = rel.split_once('/')?;
    (!rest.contains('/')).then(|| ContentKind::ALL.into_iter().find(|k| k.folder() == folder)).flatten()
}

/// По чему узнаём один и тот же мод в разных версиях: id из jar и проект на Modrinth/CurseForge.
fn identities(rel: &str, file: Option<&Path>, sha1: &str, index: &content::Index) -> BTreeSet<String> {
    let mut out = BTreeSet::from([format!("path:{rel}")]);
    if content_kind(rel) == Some(ContentKind::Mod) {
        if let Some(meta) = file.and_then(crate::modmeta::read).filter(|m| !m.id.is_empty()) {
            out.insert(format!("mod:{}", meta.id));
        }
    }
    if let Some(Some(meta)) = index.known.get(sha1) {
        out.insert(format!("project:{}", meta.project_key()));
    }
    out
}

fn disabled(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(DISABLED);
    PathBuf::from(name)
}

fn walk(dir: &Path, prefix: &str, out: &mut Vec<String>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let rel = format!("{prefix}{}", entry.file_name().to_string_lossy());
        if entry.file_type()?.is_dir() {
            walk(&entry.path(), &format!("{rel}/"), out)?;
        } else {
            out.push(rel);
        }
    }
    Ok(())
}

/// Перенос файлов с журналом: при ошибке всё возвращается на места.
#[derive(Default)]
struct Journal(Vec<(PathBuf, PathBuf)>);

impl Journal {
    fn mv(&mut self, from: PathBuf, to: PathBuf) -> Result<()> {
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&from, &to)?;
        self.0.push((from, to));
        Ok(())
    }

    fn undo(self) {
        for (from, to) in self.0.into_iter().rev() {
            if let Err(e) = std::fs::rename(&to, &from) {
                eprintln!("pack update rollback {}: {e}", from.display());
            }
        }
    }
}

/// Завершённый перенос: его ещё можно отменить, пока не записано остальное состояние сборки.
pub(super) struct Merged {
    /// Моды игрока, из-за которых копия из модпака поставлена выключенной
    pub(super) kept: Vec<String>,
    /// Точно такие же файлы уже были у игрока — модпаку они не принадлежат
    pub(super) foreign: Vec<String>,
    journal: Journal,
}

impl Merged {
    pub(super) fn undo(self) {
        self.journal.undo();
    }
}

/// Переносит собранную в `staging` версию в папку игры. Заменённые файлы уходят в `stash`.
pub(super) fn merge(game: &Path, staging: &Path, stash: &Path, old: &PackFiles, new: &PackFiles, index: &content::Index) -> Result<Merged> {
    let mut journal = Journal::default();
    match merge_with(&mut journal, game, staging, stash, old, new, index) {
        Ok((kept, foreign)) => Ok(Merged { kept, foreign, journal }),
        Err(e) => {
            journal.undo();
            Err(e)
        }
    }
}

fn merge_with(
    journal: &mut Journal,
    game: &Path,
    staging: &Path,
    stash: &Path,
    old: &PackFiles,
    new: &PackFiles,
    index: &content::Index,
) -> Result<(Vec<String>, Vec<String>)> {
    // Моды модпака, от которых игрок отказался: выключил или удалил
    let mut declined: BTreeSet<String> = BTreeSet::new();
    let mut skip: HashSet<String> = HashSet::new();

    for (rel, sha1) in old {
        if PERSONAL.contains(&rel.as_str()) {
            continue;
        }
        let path = safe_join(game, rel)?;
        let off = disabled(&path);
        let is_content = content_kind(rel).is_some();
        let current = if path.is_file() {
            path.clone()
        } else if is_content && off.is_file() {
            off.clone()
        } else {
            // Без хеша не отличить удалённый файл от так и не скачанного вручную
            if is_content && !sha1.is_empty() {
                declined.extend(identities(rel, None, sha1, index));
            }
            continue;
        };
        let modified = !sha1.is_empty() && sha1_file(&current)? != *sha1;
        if is_content {
            // Под тем же именем лежит уже другой файл — это мод игрока
            if modified {
                continue;
            }
            if current == off {
                declined.extend(identities(rel, Some(&current), sha1, index));
            }
        } else if !sha1.is_empty() && new.get(rel) == Some(sha1) {
            // Модпак этот файл не менял — настройки игрока остаются
            skip.insert(rel.clone());
            continue;
        }
        let name = current.strip_prefix(game).unwrap_or(&current);
        journal.mv(current.clone(), stash.join(name))?;
    }

    // Всё, что осталось в папках контента, принадлежит игроку
    let mut own: Vec<(BTreeSet<String>, String)> = vec![];
    for kind in ContentKind::ALL {
        let Ok(entries) = std::fs::read_dir(game.join(kind.folder())) else { continue };
        for entry in entries.flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            if !entry.path().is_file() || file.ends_with(DISABLED) {
                continue;
            }
            let sha1 = sha1_file(&entry.path())?;
            own.push((identities(&format!("{}/{file}", kind.folder()), Some(&entry.path()), &sha1, index), file));
        }
    }

    let mut incoming = vec![];
    walk(staging, "", &mut incoming)?;
    incoming.sort();
    let (mut kept, mut foreign) = (vec![], vec![]);
    for rel in incoming {
        let from = safe_join(staging, &rel)?;
        let mut to = safe_join(game, &rel)?;
        if skip.contains(&rel) || (PERSONAL.contains(&rel.as_str()) && to.exists()) {
            continue;
        }
        if content_kind(&rel).is_some() {
            let sha1 = new.get(&rel).cloned().unwrap_or_default();
            if to.is_file() && sha1_file(&to)? == sha1 {
                foreign.push(rel);
                continue;
            }
            let ids = identities(&rel, Some(&from), &sha1, index);
            let mine = own.iter().find(|(o, _)| !o.is_disjoint(&ids));
            if let Some((_, file)) = mine {
                kept.push(file.clone());
            }
            if mine.is_some() || !declined.is_disjoint(&ids) {
                to = disabled(&to);
            }
            if to.exists() {
                continue;
            }
        } else if to.exists() {
            journal.mv(to.clone(), stash.join(&rel))?;
        }
        journal.mv(from, to)?;
    }
    kept.sort();
    kept.dedup();
    Ok((kept, foreign))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct Dirs {
        root: PathBuf,
        game: PathBuf,
        staging: PathBuf,
        stash: PathBuf,
    }

    impl Dirs {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("shard-pack-update-{}", uuid::Uuid::new_v4()));
            let dirs = Self { game: root.join("game"), staging: root.join("staging"), stash: root.join("stash"), root };
            std::fs::create_dir_all(&dirs.game).unwrap();
            std::fs::create_dir_all(&dirs.staging).unwrap();
            dirs
        }
    }

    impl Drop for Dirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn put(dir: &Path, rel: &str, body: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn put_mod(dir: &Path, rel: &str, id: &str, version: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        zip.start_file("fabric.mod.json", zip::write::SimpleFileOptions::default()).unwrap();
        write!(zip, r#"{{"id":"{id}","name":"{id}","version":"{version}"}}"#).unwrap();
        zip.finish().unwrap();
    }

    fn list(dir: &Path) -> PackFiles {
        let mut files = vec![];
        walk(dir, "", &mut files).unwrap();
        hash_files(dir, &files)
    }

    fn run(d: &Dirs, old: &PackFiles) -> Merged {
        merge(&d.game, &d.staging, &d.stash, old, &list(&d.staging), &content::Index::default()).unwrap()
    }

    fn read(dir: &Path, rel: &str) -> String {
        std::fs::read_to_string(dir.join(rel)).unwrap()
    }

    #[test]
    fn replaces_pack_mods_and_keeps_own() {
        let d = Dirs::new();
        put_mod(&d.game, "mods/sodium-1.jar", "sodium", "1");
        let old = list(&d.game);
        put_mod(&d.game, "mods/minimap.jar", "minimap", "1");
        put_mod(&d.staging, "mods/sodium-2.jar", "sodium", "2");
        assert!(run(&d, &old).kept.is_empty());
        assert!(!d.game.join("mods/sodium-1.jar").exists());
        assert!(d.game.join("mods/sodium-2.jar").exists());
        assert!(d.game.join("mods/minimap.jar").exists());
        assert!(d.stash.join("mods/sodium-1.jar").exists());
    }

    #[test]
    fn own_copy_of_a_pack_mod_wins() {
        let d = Dirs::new();
        put_mod(&d.game, "mods/sodium-1.jar", "sodium", "1");
        let old = list(&d.game);
        // Игрок обновил мод модпака сам
        std::fs::remove_file(d.game.join("mods/sodium-1.jar")).unwrap();
        put_mod(&d.game, "mods/sodium-3.jar", "sodium", "3");
        put_mod(&d.staging, "mods/sodium-2.jar", "sodium", "2");
        assert_eq!(run(&d, &old).kept, ["sodium-3.jar"]);
        assert!(d.game.join("mods/sodium-3.jar").exists());
        assert!(!d.game.join("mods/sodium-2.jar").exists());
        assert!(d.game.join("mods/sodium-2.jar.disabled").exists());
    }

    #[test]
    fn identical_own_file_stays_own() {
        let d = Dirs::new();
        put_mod(&d.game, "mods/minimap.jar", "minimap", "1");
        std::fs::create_dir_all(d.staging.join("mods")).unwrap();
        std::fs::copy(d.game.join("mods/minimap.jar"), d.staging.join("mods/minimap.jar")).unwrap();
        let merged = run(&d, &PackFiles::new());
        assert_eq!(merged.foreign, ["mods/minimap.jar"]);
        assert!(!d.game.join("mods/minimap.jar.disabled").exists());
    }

    #[test]
    fn disabled_pack_mod_stays_disabled() {
        let d = Dirs::new();
        put_mod(&d.game, "mods/sodium-1.jar", "sodium", "1");
        let old = list(&d.game);
        std::fs::rename(d.game.join("mods/sodium-1.jar"), d.game.join("mods/sodium-1.jar.disabled")).unwrap();
        put_mod(&d.staging, "mods/sodium-2.jar", "sodium", "2");
        assert!(run(&d, &old).kept.is_empty());
        assert!(!d.game.join("mods/sodium-1.jar.disabled").exists());
        assert!(!d.game.join("mods/sodium-2.jar").exists());
        assert!(d.game.join("mods/sodium-2.jar.disabled").exists());
    }

    #[test]
    fn configs_are_merged() {
        let d = Dirs::new();
        for f in ["config/same.toml", "config/changed.toml", "config/gone.toml", "options.txt"] {
            put(&d.game, f, "pack 1");
        }
        let old = list(&d.game);
        for f in ["config/same.toml", "config/changed.toml", "options.txt"] {
            put(&d.game, f, "player");
        }
        put(&d.staging, "config/same.toml", "pack 1");
        put(&d.staging, "config/changed.toml", "pack 2");
        put(&d.staging, "options.txt", "pack 2");
        run(&d, &old);
        assert_eq!(read(&d.game, "config/same.toml"), "player");
        assert_eq!(read(&d.game, "config/changed.toml"), "pack 2");
        assert_eq!(read(&d.stash, "config/changed.toml"), "player");
        assert_eq!(read(&d.game, "options.txt"), "player");
        assert!(!d.game.join("config/gone.toml").exists());
    }

    #[test]
    fn undo_restores_everything() {
        let d = Dirs::new();
        put_mod(&d.game, "mods/a-1.jar", "a", "1");
        put(&d.game, "config/a.toml", "old");
        let old = list(&d.game);
        put_mod(&d.staging, "mods/a-2.jar", "a", "2");
        put(&d.staging, "config/a.toml", "new");
        run(&d, &old).undo();
        assert_eq!(list(&d.game), old);
    }

    #[test]
    fn reads_old_list_format() {
        let root = std::env::temp_dir().join(format!("shard-pack-list-{}", uuid::Uuid::new_v4()));
        let paths = Paths::new(root.clone());
        let dir = paths.instance_dir("x").unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        assert!(load_list(&paths, "x").is_none());
        std::fs::write(dir.join(super::super::PACK_FILES), r#"["mods/a.jar"]"#).unwrap();
        assert_eq!(load_list(&paths, "x").unwrap(), PackFiles::from([("mods/a.jar".into(), String::new())]));
        let new = PackFiles::from([("mods/a.jar".into(), "aa".into())]);
        save_list(&paths, "x", &new).unwrap();
        assert_eq!(load_list(&paths, "x").unwrap(), new);
        std::fs::remove_dir_all(root).unwrap();
    }
}
