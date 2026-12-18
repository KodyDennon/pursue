import {
	WAR_GOV_ORIGIN,
	getBundledSourceRules,
	ruleCandidates,
	type WarGovSourceRules
} from './sourceRules';

function absolutizeWarGovUrl(value: string): string {
	const trimmed = value.trim();
	if (trimmed.startsWith('/')) return `${WAR_GOV_ORIGIN}${trimmed}`;
	return trimmed;
}

function isActiveUfoCsv(value: string, rules: WarGovSourceRules): boolean {
	try {
		const url = new URL(absolutizeWarGovUrl(value));
		// The origin check is hard-coded: remote rules can change *where on war.gov* the CSV
		// lives, never which host the app downloads from.
		return (
			url.origin === WAR_GOV_ORIGIN &&
			new RegExp(rules.csv_path_pattern, 'i').test(url.pathname + url.search)
		);
	} catch {
		return false;
	}
}

/**
 * Finds the active records CSV URL in the WAR.gov UFO page HTML. Rule sets are tried in
 * order (remote first, bundled last); within a set, discovery rules are tried in order.
 */
export function discoverWarGovCsvUrl(
	html: string,
	ruleSets: WarGovSourceRules[] = [getBundledSourceRules()]
): string {
	for (const rules of ruleSets) {
		for (const rule of rules.discovery) {
			for (const candidate of ruleCandidates(rule, html)) {
				if (isActiveUfoCsv(candidate, rules)) return absolutizeWarGovUrl(candidate);
			}
		}
	}

	throw new Error('Unable to find active WAR.gov UFO CSV in https://www.war.gov/UFO/');
}

/**
 * Fetches each rule set's page (once per distinct URL) and returns the first CSV URL found.
 */
export async function resolveWarGovCsvUrl(
	ruleSets: WarGovSourceRules[],
	fetchImpl: typeof fetch = fetch
): Promise<{ csvUrl: string; rules: WarGovSourceRules }> {
	const pages = new Map<string, string>();
	let lastError: unknown = null;
	for (const rules of ruleSets) {
		try {
			let html = pages.get(rules.page_url);
			if (html === undefined) {
				const page = await fetchImpl(rules.page_url, { cache: 'no-store' });
				if (!page.ok) {
					throw new Error(`WAR.gov UFO page HTTP ${page.status}: ${page.statusText}`);
				}
				html = await page.text();
				pages.set(rules.page_url, html);
			}
			return { csvUrl: discoverWarGovCsvUrl(html, [rules]), rules };
		} catch (error) {
			lastError = error;
		}
	}
	throw lastError ?? new Error('Unable to find active WAR.gov UFO CSV in https://www.war.gov/UFO/');
}

export function validateWarGovCsv(
	csvText: string,
	rules: WarGovSourceRules = getBundledSourceRules()
): void {
	const firstLine = csvText.replace(/^\uFEFF/, '').split(/\r?\n/, 1)[0] ?? '';
	// 'PDF | Image Link'/'DVIDS Video ID'/'Modal Image' drive downloads directly — if war.gov
	// renames one of these, every record would silently classify as metadata-only and every
	// download would be skipped even though sync itself "succeeds". Fail fast here instead.
	for (const header of rules.required_headers) {
		if (!firstLine.includes(header)) {
			throw new Error(`WAR.gov CSV is missing required header: ${header}`);
		}
	}
	if (firstLine.includes('<!DOCTYPE') || firstLine.includes('<html')) {
		throw new Error('WAR.gov CSV request returned HTML instead of CSV');
	}
}
