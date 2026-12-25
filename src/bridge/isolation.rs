use super::*;
use crate::protocol::LoginProfile;

fn account_store(base: &AppPaths, mid: &str) -> Result<(AppPaths, SqliteStore)> {
    let trimmed = mid.trim();
    anyhow::ensure!(
        !trimmed.is_empty() && trimmed != "unknown_mid",
        "บัญชีไม่มีรหัสผู้ใช้ที่ถูกต้อง"
    );
    let mut paths = base.for_account(trimmed);
    paths.ensure_dirs()?;
    // A legacy DB without reliable ownership stays untouched. Once bound, it
    // never changes owner, including when the user clears their local history.
    if !paths.db_path.exists() && base.db_path.exists() {
        let mut legacy = SqliteStore::open(&base.db_path)?;
        if legacy.bind_legacy_owner(mid)? {
            paths.db_path = base.db_path.clone();
        }
    }
    let store = SqliteStore::open(&paths.db_path)?;
    crate::config::set_private_permissions(&paths.db_path)?;
    Ok((paths, store))
}

impl WorkerCtx {
    pub(super) fn allow_command(&self, cmd: &UiCommand) -> bool {
        match cmd {
            UiCommand::RestoreSession => {
                self.my_mid().is_none() && !self.authenticating.swap(true, Ordering::AcqRel)
            }
            UiCommand::StartQrLogin => {
                if self.my_mid().is_some() {
                    return false;
                }
                // Allow cancelling/regenerating an in-flight QR login attempt.
                self.authenticating.store(true, Ordering::Release);
                true
            }
            UiCommand::Flush(_)
            | UiCommand::UpdateNotificationSound(_)
            | UiCommand::UpdateDesktopNotification(_)
            | UiCommand::WindowFocusChanged(_) => true,
            _ => self.my_mid().is_some(),
        }
    }

    pub(super) async fn activate(&mut self, base: AppPaths, profile: LoginProfile) -> Result<()> {
        let mid = profile.my_mid.clone();
        let (paths, store) =
            tokio::task::spawn_blocking(move || account_store(&base, &mid)).await??;
        self.media = MediaCacheManager::new(paths.clone())?;
        self.store = Arc::new(StdMutex::new(store));
        self.db_path = paths.db_path;
        self.retired = Arc::new(AtomicBool::new(false));
        self.my_mid = Arc::new(StdMutex::new(None));
        self.active_chat_mid = Arc::new(StdMutex::new(None));
        self.chat_mutation_seq = Arc::new(AtomicU64::new(0));
        self.local_chat_mutations = Arc::new(StdMutex::new(HashMap::new()));
        self.refresh_in_flight = Arc::new(AtomicBool::new(false));
        self.automation = Default::default();
        self.downloads = Default::default();
        self.cache_epoch = Arc::new(AtomicU64::new(0));
        self.emit(BackendEvent::AccountDatabase(self.db_path.clone()));
        self.restore_composer(profile.my_mid.clone()).await;
        self.reload_automation(profile.my_mid.clone()).await;
        self.set_my_mid(Some(profile.my_mid.clone()));
        self.emit(BackendEvent::AuthStateChanged(AuthState::LoggedIn {
            my_mid: profile.my_mid,
            display_name: profile.display_name,
        }));
        self.emit_saved_tabs().await;
        self.spawn_refresh_sticker_packs();
        if let Err(err) = self.backend.start_listening(self.incoming_tx.clone()).await {
            self.emit(BackendEvent::ConnectionStateChanged(
                crate::domain::ConnectionState::Disconnected(err.to_string()),
            ));
            self.emit(BackendEvent::ErrorToast(format!(
                "Failed to start real-time listener: {err}"
            )));
        }
        self.emit_cached_chats().await;
        self.spawn_refresh_chats();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accounts_cannot_reuse_each_others_cache_or_tabs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let base = AppPaths::from_base_dirs(
            tmp.path().join("data"),
            tmp.path().join("cache"),
            tmp.path().join("config"),
        );
        let (a, first) = account_store(&base, "../alice")?;
        assert!(a.db_path.starts_with(&base.data_dir));
        first.set_meta(OPEN_TABS_META_KEY, "private")?;
        std::fs::write(a.images_dir.join("same.jpg"), "private")?;
        let (b, other) = account_store(&base, "bob")?;
        assert_ne!(a.db_path, b.db_path);
        assert!(!b.images_dir.join("same.jpg").exists());
        assert!(other.get_meta(OPEN_TABS_META_KEY)?.is_none());
        let (_, again) = account_store(&base, "../alice")?;
        assert_eq!(
            again.get_meta(OPEN_TABS_META_KEY)?.as_deref(),
            Some("private")
        );
        Ok(())
    }
    #[test]
    fn legacy_data_requires_a_unique_matching_owner() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let base = AppPaths::from_base_dirs(
            tmp.path().join("data"),
            tmp.path().join("cache"),
            tmp.path().join("config"),
        );
        let mut old = SqliteStore::open(&base.db_path)?;
        old.set_meta(OPEN_TABS_META_KEY, "old")?;
        assert!(!old.bind_legacy_owner("a")?);
        old.save_draft("a", "x", "hello")?;
        old.save_draft("b", "y", "hello")?;
        assert!(!old.bind_legacy_owner("a")?);
        old.save_draft("b", "y", "")?;
        assert_ne!(account_store(&base, "b")?.0.db_path, base.db_path);
        assert_eq!(account_store(&base, "a")?.0.db_path, base.db_path);
        old.clear_all()?;
        assert!(!old.bind_legacy_owner("b")?);
        Ok(())
    }

    #[test]
    fn account_store_rejects_empty_and_unknown_mid() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let base = AppPaths::from_base_dirs(
            tmp.path().join("data"),
            tmp.path().join("cache"),
            tmp.path().join("config"),
        );
        assert!(account_store(&base, "").is_err());
        assert!(account_store(&base, "   ").is_err());
        assert!(account_store(&base, "unknown_mid").is_err());
        assert!(account_store(&base, " unknown_mid ").is_err());
        Ok(())
    }
}
