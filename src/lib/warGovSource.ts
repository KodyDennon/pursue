const WAR_GOV_ORIGIN = 'https://www.war.gov';
const WAR_GOV_UFO_CSV_PATH =
	/^\/Portals\/1\/Interactive\/\d{4}\/UFO\/[^"'<>]+\.csv(?:\?[^"'<>]*)?$/i;

function absolutizeWarGovUrl(value: string): string {
	const trimmed = value.trim();
	if (trimmed.startsWith('/')) return `${WAR_GOV_ORIGIN}${trimmed}`;
	return trimmed;
}

function isActiveUfoCsv(value: string): boolean {
	const absolute = absolutizeWarGovUrl(value);
	try {
		const url = new URL(absolute);
		return url.origin === WAR_GOV_ORIGIN && WAR_GOV_UFO_CSV_PATH.test(url.pathname + url.search);
	} catch {
		return false;
	}
}

export function discoverWarGovCsvUrl(html: string): string {
	// Current page markup (release 9+): the records CSV is configured on the app container,
	// e.g. <div id="aaro" data-records-csv="/Portals/1/Interactive/2026/UFO/uap-data.csv?release=9v4">.
	const recordsAttrPattern = /\bdata-records-csv\s*=\s*["']([^"']+)["']/gi;
	for (const match of html.matchAll(recordsAttrPattern)) {
		const candidate = match[1]?.replace(/&amp;/gi, '&');
		if (candidate && isActiveUfoCsv(candidate)) return absolutizeWarGovUrl(candidate);
	}

	// Legacy page markup: the CSV was assigned in an inline script.
	const scriptCsvPattern = /const\s+csvUrl\s*=\s*["']([^"']+\.csv(?:\?[^"']*)?)["']/gi;
	for (const match of html.matchAll(scriptCsvPattern)) {
		const candidate = match[1];
		if (candidate && isActiveUfoCsv(candidate)) return absolutizeWarGovUrl(candidate);
	}

	throw new Error('Unable to find active WAR.gov UFO CSV in https://www.war.gov/UFO/');
}

export function validateWarGovCsv(csvText: string): void {
	const firstLine = csvText.replace(/^\uFEFF/, '').split(/\r?\n/, 1)[0] ?? '';
	// 'PDF | Image Link'/'DVIDS Video ID'/'Modal Image' drive downloads directly \u2014 if war.gov
	// renames one of these, every record would silently classify as metadata-only and every
	// download would be skipped even though sync itself "succeeds". Fail fast here instead.
	const requiredHeaders = [
		'Release Date',
		'Title',
		'Type',
		'Agency',
		'PDF | Image Link',
		'DVIDS Video ID',
		'Modal Image'
	];
	for (const header of requiredHeaders) {
		if (!firstLine.includes(header)) {
			throw new Error(`WAR.gov CSV is missing required header: ${header}`);
		}
	}
	if (firstLine.includes('<!DOCTYPE') || firstLine.includes('<html')) {
		throw new Error('WAR.gov CSV request returned HTML instead of CSV');
	}
}
