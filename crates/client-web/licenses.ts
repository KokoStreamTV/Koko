/** Builds a self-contained license page from the packages used by Koko and its browser client. */
import { execFile } from 'node:child_process';
import { readdirSync, readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { promisify } from 'node:util';
import { escapeHtml } from './src/app/format';

const run = promisify(execFile);
export const pdfAssetFolders = ['cmaps', 'standard_fonts', 'wasm'];

interface Package {
  name: string;
  version: string;
  license?: string;
  files: { name: string; text: string }[];
}

interface Crate {
  name: string;
  version: string;
  license: string | null;
  license_file: string | null;
  manifest_path: string;
}

/** Only read ordinary notice files in the supplied package directory, never symlinks. */
function notices(directory: string, declared?: string | null): Package['files'] {
  return readdirSync(directory, { withFileTypes: true })
    .filter(file => file.isFile() && (file.name === declared || /^(?:licen[cs]es?|copying|notice|unlicense)(?:[._-]|$)/i.test(file.name)))
    .map(file => file.name).sort()
    .map(name => ({ name, text: readFileSync(join(directory, name), 'utf8') }));
}

/** Cargo metadata supplies source paths. Tree selects normal edges with the build's actual feature set. */
async function serverPackages(root: string): Promise<Package[]> {
  const target = process.env.CARGO_BUILD_TARGET || (await run('rustc', ['--print', 'host-tuple'], { cwd: root })).stdout.trim();
  const args = ['--locked', '--manifest-path', '../server/Cargo.toml', '--color', 'never'];
  if (process.env.KOKO_NO_DEFAULT_FEATURES === 'true') args.push('--no-default-features');
  const options = { cwd: root, maxBuffer: 32 * 1024 * 1024 };
  const metadata = await run('cargo', ['metadata', ...args, '--format-version', '1', '--filter-platform', target], options);
  const { packages }: { packages: Crate[] } = JSON.parse(metadata.stdout);
  const tree = await run('cargo', ['tree', ...args, '--target', target, '--edges', 'normal', '--prefix', 'none'], options);
  // Discard Koko itself and suffixes like "(proc-macro)" or "(*)". Keep distinct versions.
  const selected = new Set(tree.stdout.trim().split(/\r?\n/).slice(1).map(line => line.split(' ', 2).join(' ')));
  const crates = packages.filter(pkg => selected.has(`${pkg.name} v${pkg.version}`));
  if (!selected.size || crates.length !== selected.size) throw new Error('Cannot match the Koko dependency tree to Cargo metadata');
  return crates.map(pkg => ({
    name: pkg.name, version: pkg.version, license: pkg.license ?? undefined,
    files: notices(dirname(pkg.manifest_path), pkg.license_file),
  }));
}

/** Include transitive production dependencies and notices copied with the PDF reader assets. */
function clientPackages(root: string): Package[] {
  const { packages } = JSON.parse(readFileSync(join(root, 'package-lock.json'), 'utf8'));
  const result: Package[] = [];
  for (const path of Object.keys(packages)) {
    const pkg = packages[path];
    if (!path || pkg.dev || pkg.optional) continue;
    if (!path.startsWith('node_modules/') || path.split('/').includes('..') || path.includes('\\')) {
      throw new Error(`Unexpected dependency path: ${path}`);
    }
    const directory = join(root, path);
    const name = path.slice(path.lastIndexOf('node_modules/') + 'node_modules/'.length);
    const files = notices(directory);
    if (name === 'pdfjs-dist') {
      for (const folder of pdfAssetFolders) {
        for (const file of notices(join(directory, folder))) {
          files.push({ name: `${folder}/${file.name}`, text: file.text });
        }
      }
    }
    result.push({ name, version: pkg.version, license: pkg.license, files });
  }
  return result;
}

/** Share only byte-identical texts so package-specific attribution stays intact. */
export function renderLicenses(client: Package[], server: Package[]): string {
  const texts = new Map<string, number>();
  function fileLink(file: Package['files'][number]): string {
    if (!texts.has(file.text)) texts.set(file.text, texts.size + 1);
    return `<a href="#notice-${texts.get(file.text)}">${escapeHtml(file.name)}</a>`;
  }

  function row(pkg: Package): string {
    const links = pkg.files.map(fileLink).join(' · ') || 'No bundled text';
    return `<tr><th scope="row">${escapeHtml(pkg.name)} <small>${escapeHtml(pkg.version)}</small></th>
      <td>${escapeHtml(pkg.license || 'See package files')}</td><td>${links}</td></tr>`;
  }

  function section(id: string, title: string, packages: Package[]): string {
    const sorted = packages.toSorted((a, b) => a.name.localeCompare(b.name, 'en') || a.version.localeCompare(b.version, 'en'));
    return `<h2 id="${id}">${title} (${sorted.length})</h2>
      <table><thead><tr><th>Package</th><th>Declared license</th><th>Included notices</th></tr></thead>
      <tbody>${sorted.map(row).join('\n')}</tbody></table>`;
  }

  const listings = section('client', 'Web client', client) + section('server', 'Server', server);
  const notices = Array.from(texts, ([text, id]) => `<article id="notice-${id}">
    <h3>Notice ${id}</h3><a href="#top">Back to packages</a><pre>${escapeHtml(text)}</pre></article>`);
  return `<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Dependency licenses · Koko</title>
<style>
  :root { color-scheme: light dark; font: 100%/1.55 system-ui, sans-serif; }
  body { max-width: 68rem; margin: auto; padding: 1rem; overflow-wrap: anywhere; }
  table { border-collapse: collapse; width: 100%; table-layout: fixed; text-align: left; }
  th, td { padding: .6rem .35rem; vertical-align: top; border-bottom: 1px solid #8886; }
  small { display: block; font-weight: normal; }
  pre { white-space: pre-wrap; font-size: .9rem; }
  article { border-top: 2px solid #8886; margin-block: 2rem; }
  article:target { border-color: LinkText; }
  @media (max-width: 38rem) { table { font-size: .85rem; } }
</style></head>
<body id="top"><main><h1>Koko dependency licenses</h1>
<nav><a href="#client">Web client</a> · <a href="#server">Server</a> · <a href="#notices">License texts</a></nav>
<p>Find a package with your browser’s search. Follow its file links to read the notices included in this build.</p>
${listings}<h2 id="notices">License texts and notices</h2>${notices.join('\n')}
</main></body></html>`;
}

/** Generate the same document for development and installed builds. */
export async function buildLicenses(root: string): Promise<string> {
  return renderLicenses(clientPackages(root), await serverPackages(root));
}
