import { describe, expect, test } from 'bun:test';
import {
	getBundledSourceRules,
	loadWarGovSourceRules,
	parseSourceRules,
	type WarGovSourceRules
} from './sourceRules';
import { discoverWarGovCsvUrl, resolveWarGovCsvUrl, validateWarGovCsv } from './warGovSource';

const bundled = getBundledSourceRules();

function memoryStorage(initial: Record<string, string> = {}) {
	const data = { ...initial };
	return {
		data,
		getItem: (k: string) => data[k] ?? null,
		setItem: (k: string, v: string) => {
			data[k] = v;
		}
	};
}

function jsonResponse(body: unknown, status = 200): Response {
	return new Response(JSON.stringify(body), { status });
}

describe('source rules parsing', () => {
	test('bundled rules are valid', () => {
		expect(bundled.origin).toBe('bundled');
		expect(bundled.discovery.length > 0).toBe(true);
	});

	test('rejects a page_url off war.gov', () => {
		expect(parseSourceRules({ ...bundled, page_url: 'https://evil.example/UFO/' })).toBeNull();
	});

	test('rejects unknown schema versions and rule types', () => {
		expect(parseSourceRules({ ...bundled, schema: 2 })).toBeNull();
		expect(parseSourceRules({ ...bundled, discovery: [{ type: 'eval', name: 'x' }] })).toBeNull();
	});

	test('rejects invalid regex and unsafe attribute names', () => {
		expect(parseSourceRules({ ...bundled, csv_path_pattern: '(' })).toBeNull();
		expect(
			parseSourceRules({ ...bundled, discovery: [{ type: 'attribute', name: 'a"b' }] })
		).toBeNull();
	});
});

describe('remote rules loading', () => {
	const remote = {
		...bundled,
		origin: undefined,
		discovery: [{ type: 'attribute', name: 'data-new-records' }]
	};

	test('uses remote rules first, bundled second, and caches the remote copy', async () => {
		const storage = memoryStorage();
		const sets = await loadWarGovSourceRules({
			fetchImpl: (async () => jsonResponse(remote)) as unknown as typeof fetch,
			storage
		});
		expect(sets.map((s) => s.origin).join()).toBe(['remote', 'bundled'].join());
		expect(Object.keys(storage.data).length).toBe(1);
	});

	test('falls back to the cached copy when offline', async () => {
		const storage = memoryStorage();
		await loadWarGovSourceRules({
			fetchImpl: (async () => jsonResponse(remote)) as unknown as typeof fetch,
			storage
		});
		const sets = await loadWarGovSourceRules({
			fetchImpl: (async () => {
				throw new Error('offline');
			}) as unknown as typeof fetch,
			storage
		});
		expect(sets.map((s) => s.origin).join()).toBe(['cached', 'bundled'].join());
	});

	test('ignores an invalid remote file and keeps bundled rules', async () => {
		const sets = await loadWarGovSourceRules({
			fetchImpl: (async () =>
				jsonResponse({ schema: 1, page_url: 'https://evil.example/' })) as unknown as typeof fetch,
			storage: memoryStorage()
		});
		expect(sets.map((s) => s.origin).join()).toBe(['bundled'].join());
	});

	test('a page layout change is fixed by remote rules alone', async () => {
		const html = `<section data-new-records="/Portals/1/Interactive/2027/UFO/uap-data.csv"></section>`;
		expect(() => discoverWarGovCsvUrl(html)).toThrow(/active WAR.gov UFO CSV/i);

		const sets = await loadWarGovSourceRules({
			fetchImpl: (async () => jsonResponse(remote)) as unknown as typeof fetch,
			storage: null
		});
		expect(discoverWarGovCsvUrl(html, sets)).toBe(
			'https://www.war.gov/Portals/1/Interactive/2027/UFO/uap-data.csv'
		);
	});

	test('remote rules cannot redirect the CSV download off war.gov', () => {
		const hostile: WarGovSourceRules = {
			...bundled,
			csv_path_pattern: '.*',
			discovery: [{ type: 'regex', pattern: 'href="([^"]+\\.csv)"' }]
		};
		const html = `<a href="https://evil.example/Portals/1/Interactive/2026/UFO/uap-data.csv">x</a>`;
		expect(() => discoverWarGovCsvUrl(html, [hostile])).toThrow(/active WAR.gov UFO CSV/i);
	});
});

describe('resolveWarGovCsvUrl', () => {
	test('fetches the page once and returns the matching rule set', async () => {
		let calls = 0;
		const html = `<div data-records-csv="/Portals/1/Interactive/2026/UFO/uap-data.csv?release=9v4"></div>`;
		const fetchImpl = (async () => {
			calls++;
			return new Response(html);
		}) as unknown as typeof fetch;
		const broken: WarGovSourceRules = {
			...bundled,
			origin: 'remote',
			discovery: [{ type: 'attribute', name: 'data-missing' }]
		};
		const { csvUrl, rules } = await resolveWarGovCsvUrl([broken, bundled], fetchImpl);
		expect(csvUrl).toBe(
			'https://www.war.gov/Portals/1/Interactive/2026/UFO/uap-data.csv?release=9v4'
		);
		expect(rules.origin).toBe('bundled');
		expect(calls).toBe(1);
	});

	test('validates headers from the chosen rules', () => {
		const rules = { ...bundled, required_headers: ['Brand New Column'] };
		expect(() => validateWarGovCsv('Title,Type\n', rules)).toThrow(/Brand New Column/);
	});
});
