import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { addToast, updateToast } from '$lib/stores/toastStore.svelte';
import { logger } from '$lib/logger';

export type UpdatePhase =
	'idle' | 'checking' | 'current' | 'available' | 'downloading' | 'installing' | 'error';

/** Mirrors `updates::AppUpdate` in src-tauri/src/updates.rs. */
interface AppUpdate {
	version: string;
	file_name: string;
	url: string;
	fallback_url: string | null;
	sha256: string | null;
	bytes: number | null;
	release_page: string | null;
	source: string;
}

interface DownloadProgress {
	downloaded: number;
	total: number;
}

class UpdateStore {
	phase = $state<UpdatePhase>('idle');
	availableVersion = $state<string | null>(null);
	target = $state<string>('detecting');
	downloadedBytes = $state(0);
	totalBytes = $state(0);
	error = $state<string | null>(null);
	downloadUrl = $state<string | null>(null);

	private automaticCheckStarted = false;
	private update: AppUpdate | null = null;

	get progressPercent(): number {
		if (this.totalBytes <= 0) return 0;
		return Math.min(100, Math.round((this.downloadedBytes / this.totalBytes) * 100));
	}

	async checkForUpdate(options: { silent?: boolean; automatic?: boolean } = {}) {
		if (options.automatic) {
			if (this.automaticCheckStarted) return;
			this.automaticCheckStarted = true;
		}
		if (this.phase === 'checking' || this.phase === 'downloading' || this.phase === 'installing') {
			return;
		}

		this.phase = 'checking';
		this.error = null;
		try {
			this.target = await invoke<string>('get_update_target');
			if (this.target === 'unsupported-development-build') {
				this.phase = 'current';
				if (!options.silent) {
					addToast({ type: 'info', message: 'Updates are only available in production builds.' });
				}
				return;
			}

			// Checked in Rust: the release sources send no CORS headers, so the webview can't.
			const update = await invoke<AppUpdate | null>('check_app_update');
			if (!update) {
				this.update = null;
				this.availableVersion = null;
				this.downloadUrl = null;
				this.phase = 'current';
				if (!options.silent) {
					addToast({ type: 'success', message: 'PURSUE is up to date.', duration: 2500 });
				}
				return;
			}

			this.update = update;
			this.availableVersion = update.version;
			this.downloadUrl = update.url;
			this.phase = 'available';

			addToast({
				type: 'info',
				message: `PURSUE v${update.version} update is available! Open Settings to install it.`,
				duration: options.automatic ? 8000 : 4000
			});
		} catch (cause) {
			this.fail(cause, !options.silent);
		}
	}

	async downloadAndInstall() {
		if (!this.update || this.phase !== 'available') {
			await this.checkForUpdate();
			if (!this.update || this.phase !== 'available') return;
		}
		const update = this.update;

		this.phase = 'downloading';
		this.downloadedBytes = 0;
		this.totalBytes = update.bytes ?? 0;
		this.error = null;

		const toastId = addToast({
			type: 'loading',
			message: `Downloading PURSUE v${update.version} update...`,
			duration: 0
		});

		const stopListening = await listen<DownloadProgress>('app-update-progress', (event) => {
			this.downloadedBytes = event.payload.downloaded;
			if (event.payload.total > 0) this.totalBytes = event.payload.total;
			updateToast(toastId, {
				message: `Downloading update... ${this.progressPercent > 0 ? `${this.progressPercent}%` : `${(this.downloadedBytes / (1024 * 1024)).toFixed(1)} MB`}`
			});
		});

		try {
			// Streams to disk and verifies size + SHA-256 before returning.
			const installerPath = await invoke<string>('download_app_update', { update });
			stopListening();

			this.phase = 'installing';
			updateToast(toastId, {
				type: 'success',
				message: 'Installer verified. Checking the database, then restarting PURSUE...',
				duration: 3000
			});

			// Integrity-checks and checkpoints the database, launches the installer, exits.
			await invoke('install_unsigned_update', { installerPath });
		} catch (cause) {
			stopListening();
			this.fail(cause, false);
			updateToast(toastId, {
				type: 'error',
				message: `Update failed: ${this.error}`,
				duration: 0
			});
		}
	}

	private fail(cause: unknown, notify: boolean) {
		this.error = cause instanceof Error ? cause.message : String(cause);
		this.phase = 'error';
		logger.error('Update operation failed:', cause);
		if (notify) {
			addToast({
				type: 'error',
				message: `Update check failed: ${this.error}`,
				duration: 0
			});
		}
	}
}

export const updateStore = new UpdateStore();
