use super::Result;
use crate::{
    addon::{Addon, AddonFolder},
    parse::parse_toc_path,
};
use std::collections::HashSet;
use std::fs::{remove_dir_all, remove_file};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// Deletes an Addon and all dependencies from disk.
pub fn delete_addons(addon_folders: &[AddonFolder]) -> Result<()> {
    for folder in addon_folders {
        let path = &folder.path;
        if path.exists() {
            remove_dir_all(path)?;
        }
    }

    Ok(())
}

/// Deletes all saved varaible files correlating to `[AddonFolder]`.
pub fn delete_saved_variables(addon_folders: &[AddonFolder], wtf_path: &Path) -> Result<()> {
    for entry in WalkDir::new(&wtf_path)
        .into_iter()
        .filter_map(std::result::Result::ok)
    {
        let path = entry.path();
        let parent_name = path
            .parent()
            .and_then(|a| a.file_name())
            .and_then(|a| a.to_str());

        if parent_name == Some("SavedVariables") {
            let file_name = path
                .file_name()
                .and_then(|a| a.to_str())
                .map(|a| a.trim_end_matches(".bak").trim_end_matches(".lua"));

            // NOTE: Will reject "Foobar_<invalid utf8>".
            if let Some(file_name_str) = file_name {
                for folder in addon_folders {
                    if file_name_str == folder.id {
                        remove_file(path)?;
                    }
                }
            }
        }
    }

    Ok(())
}

/// Unzips an `Addon` archive, and once that is done, it moves the content
/// to the `to_directory`.
/// At the end it will cleanup and remove the archive.
pub async fn install_addon(
    addon: &Addon,
    from_directory: &Path,
    to_directory: &Path,
) -> Result<Vec<AddonFolder>> {
    let source_archive = addon
        .remote_packages()
        .values()
        .any(|package| package.source_archive);
    let zip_path = from_directory.join(&addon.primary_folder_id);
    let mut zip_file = std::fs::File::open(&zip_path)?;
    let mut archive = zip::ZipArchive::new(&mut zip_file)?;

    let source_archive_entries = if source_archive {
        let mut entries = Vec::with_capacity(archive.len());
        for index in 0..archive.len() {
            let file = archive.by_index(index)?;
            #[allow(deprecated)]
            let path = archive_path(&file.sanitized_name(), true);
            entries.push((path, file.is_dir()));
        }
        Some(entries)
    } else {
        None
    };

    let repo_name = Path::new(addon.title())
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(&addon.primary_folder_id);
    let addon_dirs = source_archive_entries
        .as_ref()
        .map(|entries| {
            entries
                .iter()
                .filter(|(path, is_dir)| {
                    !*is_dir
                        && path
                            .extension()
                            .map_or(false, |ext| ext.eq_ignore_ascii_case("toc"))
                })
                .filter_map(|(path, _)| path.parent().map(Path::to_path_buf))
                .collect::<HashSet<_>>()
        })
        .unwrap_or_default();

    if source_archive && addon_dirs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "GitHub tag archive contains no addon TOC files",
        )
        .into());
    }

    // Remove all existing top level addon folders.
    for folder in addon.folders.iter() {
        let path = &folder.path;
        if path.exists() {
            remove_dir_all(path)?;
        }
    }

    // Get all new top level folders
    let new_top_level_folders = if let Some(entries) = &source_archive_entries {
        entries
            .iter()
            .filter_map(|(path, _)| source_archive_install_path(path, &addon_dirs, repo_name))
            .filter_map(|path| path.components().next().map(|c| c.as_os_str().to_owned()))
            .filter_map(|component| component.to_str().map(str::to_owned))
            .collect::<HashSet<_>>()
    } else {
        archive
            .file_names()
            .filter_map(|name| Path::new(name).components().next())
            .filter_map(|component| component.as_os_str().to_str().map(str::to_owned))
            .collect::<HashSet<_>>()
    };

    // Remove all new top level addon folders.
    for folder in new_top_level_folders {
        let path = to_directory.join(&folder);

        if path.exists() {
            let _ = std::fs::remove_dir_all(path);
        }
    }

    let mut toc_files = vec![];

    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        #[allow(deprecated)]
        let archive_entry_path = archive_path(&file.sanitized_name(), source_archive);
        let relative_path = if source_archive {
            match source_archive_install_path(&archive_entry_path, &addon_dirs, repo_name) {
                Some(path) => path,
                None => continue,
            }
        } else {
            archive_entry_path
        };
        let path = to_directory.join(&relative_path);

        if let Some(ext) = path.extension() {
            if ext.eq_ignore_ascii_case("toc") {
                toc_files.push(path.clone());
            }
        }

        if file.is_dir() {
            std::fs::create_dir_all(&path)?;
        } else {
            if let Some(p) = path.parent() {
                if !p.exists() {
                    std::fs::create_dir_all(&p)?;
                }
            }
            let mut outfile = std::fs::File::create(&path)?;
            std::io::copy(&mut file, &mut outfile)?;
        }
    }

    // Cleanup
    std::fs::remove_file(&zip_path)?;

    let mut addon_folders: Vec<_> = toc_files.iter().filter_map(|p| parse_toc_path(p)).collect();
    addon_folders.sort();
    // Needed since multi-toc can now insert folder name more than once
    addon_folders.dedup();

    Ok(addon_folders)
}

fn archive_path(path: &Path, strip_root: bool) -> PathBuf {
    if strip_root {
        path.components().skip(1).collect()
    } else {
        path.to_path_buf()
    }
}

fn source_archive_install_path(
    path: &Path,
    addon_dirs: &HashSet<PathBuf>,
    repo_name: &str,
) -> Option<PathBuf> {
    let addon_dir = addon_dirs
        .iter()
        .filter(|dir| path.starts_with(dir))
        .max_by_key(|dir| dir.components().count())?;

    if addon_dir.as_os_str().is_empty() {
        let mut install_path = PathBuf::from(repo_name);
        if path.as_os_str().is_empty() {
            return Some(install_path);
        }

        if path.components().count() == 1
            && path
                .extension()
                .map_or(false, |ext| ext.eq_ignore_ascii_case("toc"))
        {
            install_path.push(format!("{}.toc", repo_name));
            return Some(install_path);
        }

        install_path.push(path);
        Some(install_path)
    } else {
        Some(path.to_path_buf())
    }
}

#[cfg(test)]
mod test {
    use crate::config::Flavor;
    use crate::repository::RepositoryPackage;
    use std::fs;
    use std::io::Write;

    use tempfile::tempdir;
    use zip::write::FileOptions;

    use super::*;

    #[test]
    fn strips_source_archive_root_directory() {
        assert_eq!(
            archive_path(Path::new("wow-rarenet-aeb5dd0/RareNet/RareNet.toc"), true),
            PathBuf::from("RareNet/RareNet.toc")
        );
        assert_eq!(
            archive_path(Path::new("RareNet/RareNet.toc"), false),
            PathBuf::from("RareNet/RareNet.toc")
        );
    }

    #[test]
    fn installs_tag_source_archive_without_repository_wrapper() {
        let download_dir = tempdir().unwrap();
        let addon_dir = tempdir().unwrap();
        let archive_path = download_dir.path().join("RareNet");
        let mut archive = zip::ZipWriter::new(fs::File::create(&archive_path).unwrap());
        let options = FileOptions::default();

        archive
            .start_file("wow-rarenet-aeb5dd0/README.md", options)
            .unwrap();
        archive.write_all(b"repository readme").unwrap();
        archive
            .start_file("wow-rarenet-aeb5dd0/RareNet/RareNet.toc", options)
            .unwrap();
        archive
            .write_all(b"## Title: RareNet\n## Version: 0.8.2\n")
            .unwrap();
        archive
            .start_file("wow-rarenet-aeb5dd0/RareNet/Core.lua", options)
            .unwrap();
        archive.write_all(b"-- addon").unwrap();
        archive
            .start_file("wow-rarenet-aeb5dd0/Documentation/notes.txt", options)
            .unwrap();
        archive.write_all(b"not an addon folder").unwrap();
        archive
            .start_file("wow-rarenet-aeb5dd0/OtherAddon/OtherAddon.lua", options)
            .unwrap();
        archive.write_all(b"no toc, do not install").unwrap();
        archive.finish().unwrap();

        let mut addon = Addon::empty("RareNet");
        let mut repository = RepositoryPackage::from_source_url(
            Flavor::Forever,
            "https://github.com/zyra-v21/wow-rarenet".parse().unwrap(),
        )
        .unwrap();
        repository.metadata.remote_packages.insert(
            crate::repository::ReleaseChannel::Stable,
            crate::repository::RemotePackage {
                version: "v0.8.2".to_owned(),
                download_url: String::new(),
                file_id: None,
                date_time: None,
                modules: vec![],
                source_archive: true,
            },
        );
        addon.set_repository(repository);

        let folders =
            async_std::task::block_on(install_addon(&addon, download_dir.path(), addon_dir.path()))
                .unwrap();

        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].id, "RareNet");
        assert_eq!(folders[0].version.as_deref(), Some("0.8.2"));
        assert!(addon_dir.path().join("RareNet/Core.lua").exists());
        assert!(!addon_dir.path().join("README.md").exists());
        assert!(!addon_dir.path().join("Documentation").exists());
        assert!(!addon_dir.path().join("OtherAddon").exists());
        assert!(!addon_dir.path().join("wow-rarenet-aeb5dd0").exists());
    }

    #[test]
    fn installs_root_toc_archive_under_repository_name() {
        let download_dir = tempdir().unwrap();
        let addon_dir = tempdir().unwrap();
        let archive_path = download_dir.path().join("RootAddon");
        let mut archive = zip::ZipWriter::new(fs::File::create(&archive_path).unwrap());
        let options = FileOptions::default();

        archive
            .start_file("root-addon-abc123/Addon.toc", options)
            .unwrap();
        archive
            .write_all(b"## Title: Root Addon\n## Version: 1.0\n")
            .unwrap();
        archive
            .start_file("root-addon-abc123/Addon.lua", options)
            .unwrap();
        archive.write_all(b"-- addon").unwrap();
        archive.finish().unwrap();

        let mut addon = Addon::empty("RootAddon");
        let mut repository = RepositoryPackage::from_source_url(
            Flavor::Forever,
            "https://github.com/owner/root-addon".parse().unwrap(),
        )
        .unwrap();
        repository.metadata.title = Some("root-addon".to_owned());
        repository.metadata.remote_packages.insert(
            crate::repository::ReleaseChannel::Stable,
            crate::repository::RemotePackage {
                version: "v1.0".to_owned(),
                download_url: String::new(),
                file_id: None,
                date_time: None,
                modules: vec![],
                source_archive: true,
            },
        );
        addon.set_repository(repository);

        let folders =
            async_std::task::block_on(install_addon(&addon, download_dir.path(), addon_dir.path()))
                .unwrap();

        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].id, "root-addon");
        assert!(addon_dir.path().join("root-addon/root-addon.toc").exists());
        assert!(addon_dir.path().join("root-addon/Addon.lua").exists());
    }

    #[test]
    fn test_delete_saved_variables() {
        let folders = vec![
            AddonFolder {
                id: "AddonA".to_string(),
                ..Default::default()
            },
            AddonFolder {
                id: "AddonB".to_string(),
                ..Default::default()
            },
            AddonFolder {
                id: "AddonC".to_string(),
                ..Default::default()
            },
            AddonFolder {
                id: "AddonD".to_string(),
                ..Default::default()
            },
            AddonFolder {
                id: "AddonE".to_string(),
                ..Default::default()
            },
            AddonFolder {
                id: "AddonF".to_string(),
                ..Default::default()
            },
            AddonFolder {
                id: "AddonG".to_string(),
                ..Default::default()
            },
        ];

        let tempdir = tempdir().unwrap();
        let root = tempdir.path();
        let sv = root.join("SavedVariables");

        fs::create_dir_all(&sv).unwrap();

        let mut files = vec![];
        for (idx, folder) in folders.iter().enumerate() {
            let mut name = if idx % 2 == 0 {
                format!("{}.lua", &folder.id)
            } else {
                format!("{}.lua.bak", &folder.id)
            };

            // change filename of last file, it shouldn't get removed
            if idx == folders.len() - 1 {
                name = format!("{}.nonlua", &folder.id)
            }

            let path = sv.join(&name);
            fs::File::create(&path).unwrap();

            files.push(path);
        }

        delete_saved_variables(&folders, root).unwrap();

        let mut exists = 0;
        for file in files {
            if file.exists() {
                exists += 1;
            }
        }

        assert_eq!(exists, 1);
    }
}
