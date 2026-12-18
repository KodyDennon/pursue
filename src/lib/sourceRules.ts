// Remote, data-only rules for locating the WAR.gov UFO records CSV.
//
// war.gov periodically changes how its /UFO/ page references the CSV. Keeping the discovery
// rules in a small JSON file lets a scraper fix ship by editing `source-rules/war-gov.json`
// on main instead of cutting a new app release. The copy bundled at build time is always the
// fallback, so a missing, malformed or hostile remote file can never make sync worse than the
// built-in behaviour, and no rule can point the app at anything outside https://www.war.gov.

import bundledRules from '../../source-rules/war-gov.json';

export const WAR_GOV_ORIGIN = 'https://www.war.gov';
export const SUPPORTED_RULES_SCHEMA = 1;
export const REMOTE_RULES_URL =
	'https://raw.githubusercontent.com/KodyDennon/pursue/main/source-rules/war-gov.json';
const CACHE_KEY = 'pursue.sourceRules.warGov.v1';
const FETCH_TIMEOUT_MS = 5000;
const MAX_PATTERN_LENGTH = 500;
const MAX_RULES = 20;

export type DiscoveryRule =
	| { type: 'attribute'; name: string }
	| { type: 'script_const'; name: string }
	| { type: 'regex'; pattern: string };

export interface WarGovSourceRules {
	schema: number;
	page_url: string;
	csv_path_pattern: string;
	discovery: DiscoveryRule[];
	required_headers: string[];
	/** Where these rules came from; set by the loader, not by the JSON file. */
	origin?: 'remote' | 'cached' | 'bundled';
}

const IDENTIFIER = /^[A-Za-z_][\w-]{0,63}$/;

function isWarGovUrl(value: string): boolean {
	try {
		return new URL(value).origin === WAR_GOV_ORIGIN;
	} catch {
		return false;
	}
}

function compiles(pattern: string, flags = ''): boolean {
	if (pattern.length > MAX_PATTERN_LENGTH) return false;
	try {
		new RegExp(pattern, flags);
		return true;
	} catch {
		return false;
	}
}

/** Returns validated rules, or null if the input is not a usable rules document. */
export function parseSourceRules(input: unknown): WarGovSourceRules | null {
	if (!input || typeof input !== 'object') return null;
	const raw = input as Record<string, unknown>;
	if (raw.schema !== SUPPORTED_RULES_SCHEMA) return null;
	if (typeof raw.page_url !== 'string' || !isWarGovUrl(raw.page_url)) return null;
	if (typeof raw.csv_path_pattern !== 'string' || !compiles(raw.csv_path_pattern, 'i')) {
		return null;
	}
	if (!Array.isArray(raw.discovery) || raw.discovery.length === 0) return null;
	if (raw.discovery.length > MAX_RULES) return null;

	const discovery: DiscoveryRule[] = [];
	for (const entry of raw.discovery) {
		if (!entry || typeof entry !== 'object') return null;
		const rule = entry as Record<string, unknown>;
		if (
			(rule.type === 'attribute' || rule.type === 'script_const') &&
			typeof rule.name === 'string' &&
			IDENTIFIER.test(rule.name)
		) {
			discovery.push({ type: rule.type, name: rule.name });
		} else if (
			rule.type === 'regex' &&
			typeof rule.pattern === 'string' &&
			compiles(rule.pattern, 'gi')
		) {
			discovery.push({ type: 'regex', pattern: rule.pattern });
		} else {
			return null;
		}
	}

	if (
		!Array.isArray(raw.required_headers) ||
		raw.required_headers.length === 0 ||
		!raw.required_headers.every((h) => typeof h === 'string' && h.trim().length > 0)
	) {
		return null;
	}

	return {
		schema: SUPPORTED_RULES_SCHEMA,
		page_url: raw.page_url,
		csv_path_pattern: raw.csv_path_pattern,
		discovery,
		required_headers: raw.required_headers as string[]
	};
}

export function getBundledSourceRules(): WarGovSourceRules {
	const rules = parseSourceRules(bundledRules);
	if (!rules) throw new Error('Bundled source-rules/war-gov.json is invalid');
	return { ...rules, origin: 'bundled' };
}

function escapeRegExp(value: string): string {
	return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function decodeHtmlAttribute(value: string): string {
	return value
		.replace(/&amp;/gi, '&')
		.replace(/&quot;/gi, '"')
		.replace(/&#39;|&apos;/gi, "'");
}

/** Yields raw CSV URL candidates the rule finds in the page HTML, in document order. */
export function* ruleCandidates(rule: DiscoveryRule, html: string): Generator<string> {
	let pattern: RegExp;
	if (rule.type === 'attribute') {
		pattern = new RegExp(`\\b${escapeRegExp(rule.name)}\\s*=\\s*["']([^"']+)["']`, 'gi');
	} else if (rule.type === 'script_const') {
		pattern = new RegExp(
			`(?:const|let|var)\\s+${escapeRegExp(rule.name)}\\s*=\\s*["']([^"']+)["']`,
			'gi'
		);
	} else {
		pattern = new RegExp(rule.pattern, 'gi');
	}
	for (const match of html.matchAll(pattern)) {
		const value = match[1];
		if (value) yield rule.type === 'attribute' ? decodeHtmlAttribute(value) : value;
	}
}

interface StorageLike {
	getItem(key: string): string | null;
	setItem(key: string, value: string): void;
}

function defaultStorage(): StorageLike | null {
	try {
		return typeof localStorage === 'undefined' ? null : localStorage;
	} catch {
		return null;
	}
}

export interface LoadRulesOptions {
	fetchImpl?: typeof fetch;
	storage?: StorageLike | null;
	url?: string;
}

/**
 * Rule sets to try, most current first: the remote file (or the last good copy of it when
 * offline), then the bundled copy. Never throws; the bundled rules are always included.
 */
export async function loadWarGovSourceRules(
	options: LoadRulesOptions = {}
): Promise<WarGovSourceRules[]> {
	const fetchImpl = options.fetchImpl ?? fetch;
	const storage = options.storage === undefined ? defaultStorage() : options.storage;
	const bundled = getBundledSourceRules();

	let current: WarGovSourceRules | null = null;
	const controller = new AbortController();
	const timer = setTimeout(() => controller.abort(), FETCH_TIMEOUT_MS);
	try {
		const response = await fetchImpl(options.url ?? REMOTE_RULES_URL, {
			cache: 'no-store',
			signal: controller.signal
		});
		if (response.ok) {
			const parsed = parseSourceRules(await response.json());
			if (parsed) {
				current = { ...parsed, origin: 'remote' };
				try {
					storage?.setItem(CACHE_KEY, JSON.stringify(parsed));
				} catch {
					// Cache is best effort.
				}
			}
		}
	} catch {
		// Offline, blocked or timed out: fall back to cache / bundled rules.
	} finally {
		clearTimeout(timer);
	}

	if (!current) {
		try {
			const cachedText = storage?.getItem(CACHE_KEY);
			const parsed = cachedText ? parseSourceRules(JSON.parse(cachedText)) : null;
			if (parsed) current = { ...parsed, origin: 'cached' };
		} catch {
			// Corrupt cache: ignore.
		}
	}

	if (
		current &&
		JSON.stringify({ ...current, origin: undefined }) !==
			JSON.stringify({ ...bundled, origin: undefined })
	) {
		return [current, bundled];
	}
	return [bundled];
}
