// Comprueba que cada ficha del catalogo se puede descargar tal como lo haria la
// tienda: mismo agente HTTP, mismas reglas para elegir el archivo de una release
// de GitHub, la pagina que se lee al descargar (`download_page`) y cada opcion
// de `variants`. No instala ni ejecuta nada.
//
//   node scratch/audit_catalog_links.cjs [--only id1,id2] [--json salida.json]
const fs = require("node:fs");
const { execFile } = require("node:child_process");
const { promisify } = require("node:util");
const execFileAsync = promisify(execFile);

// El de src-tauri/src/download.rs: algunos servidores responden distinto segun
// quien pregunte, y lo que importa es lo que recibe la tienda.
const USER_AGENT = "CenterAppStore/5.0";
const catalogPath = "src-tauri/apps.json";
const timeoutMs = 20000;
const concurrency = 8;
const wingetConcurrency = 3;

const cli = process.argv.slice(2);
const option = (name) => {
  const index = cli.indexOf(name);
  return index >= 0 ? cli[index + 1] : undefined;
};
const only = option("--only")?.split(",").map((id) => id.trim()).filter(Boolean);
const jsonOut = option("--json");

const catalog = JSON.parse(fs.readFileSync(catalogPath, "utf8"));
const catalogIds = new Set(catalog.map((app) => app.id));

function wildmatch(pattern, value) {
  const escaped = pattern
    .toLowerCase()
    .replace(/[.+^${}()|[\]\\]/g, "\\$&")
    .replaceAll("*", ".*")
    .replaceAll("?", ".");
  return new RegExp(`^${escaped}$`, "s").test(value.toLowerCase());
}

const isHtml = (contentType) => /text\/html|application\/xhtml/i.test(contentType || "");

// Una ficha con `variants` son varias descargas: se comprueba cada opcion con
// sus `overrides` aplicados, como hace `apply_variant`.
function expand(app) {
  if (!app.variants?.options?.length) return [{ key: app.id, app }];
  return app.variants.options.map((choice) => {
    const merged = { ...app, ...(choice.overrides || {}) };
    delete merged.variants;
    return { key: `${app.id}[${choice.id}]`, app: merged };
  });
}

async function fetchWithTimeout(url, init = {}) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    return await fetch(url, {
      redirect: "follow",
      ...init,
      headers: { "user-agent": USER_AGENT, ...(init.headers || {}) },
      signal: controller.signal,
    });
  } finally {
    clearTimeout(timer);
  }
}

function sizeOf(response) {
  const range = response.headers.get("content-range")?.match(/\/(\d+)$/)?.[1];
  const length = range || response.headers.get("content-length");
  return length ? Number(length) : undefined;
}

async function probe(url) {
  let last = { ok: false, error: "Sin respuesta" };
  for (const method of ["HEAD", "GET"]) {
    try {
      const response = await fetchWithTimeout(url, {
        method,
        headers: method === "GET" ? { range: "bytes=0-0" } : {},
      });
      await response.body?.cancel();
      const result = {
        ok: response.ok || response.status === 206,
        status: response.status,
        contentType: response.headers.get("content-type") || "",
        finalUrl: response.url,
        size: sizeOf(response),
      };
      if (result.ok) return result;
      last = { ...result, error: response.statusText };
    } catch (error) {
      last = { ok: false, error: String(error.cause?.code || error.message || error) };
    }
  }
  return probeWithCurl(url, last);
}

// Lo mismo con curl, que es el descargador de respaldo de la tienda y el que
// sigue a los servidores que tratan mal a fetch (cabeceras, HTTP/2, TLS).
async function probeWithCurl(url, previous) {
  try {
    const { stdout } = await execFileAsync(
      "curl.exe",
      [
        "--location", "--silent", "--show-error", "--max-time", "40",
        "--range", "0-0", "--output", "NUL", "-A", USER_AGENT,
        "--write-out", "%{http_code}|%{content_type}|%{url_effective}",
        url,
      ],
      { encoding: "utf8", timeout: 50000, windowsHide: true },
    );
    const [code, contentType, finalUrl] = stdout.trim().split("|");
    const status = Number(code);
    return {
      ok: status >= 200 && status < 300,
      status,
      contentType: contentType || "",
      finalUrl: finalUrl || url,
      via: "curl",
      error: status >= 400 ? `HTTP ${status}` : undefined,
    };
  } catch (error) {
    return previous || { ok: false, error: String(error.stderr || error.message || error).trim() };
  }
}

// Cloudflare (HWiNFO) responde segun la huella TLS: rechaza a fetch de Node y
// deja pasar a reqwest y a curl. `cargo test sonda_paginas_de_descarga` lee las
// paginas con el cliente de la tienda; aqui curl hace de sustituto.
async function pageText(url) {
  try {
    const response = await fetchWithTimeout(url, { headers: { "cache-control": "no-cache" } });
    if (response.ok) return { ok: true, status: response.status, body: await response.text() };
    await response.body?.cancel();
  } catch {
    // curl lo intenta a continuacion.
  }
  try {
    const { stdout } = await execFileAsync(
      "curl.exe",
      ["--location", "--silent", "--max-time", "40", "-A", USER_AGENT, "--write-out", "\n%{http_code}", url],
      { encoding: "utf8", timeout: 50000, windowsHide: true, maxBuffer: 16 * 1024 * 1024 },
    );
    const cut = stdout.lastIndexOf("\n");
    const status = Number(stdout.slice(cut + 1));
    return { ok: status >= 200 && status < 300, status, body: stdout.slice(0, cut) };
  } catch (error) {
    return { ok: false, status: 0, body: "", error: String(error.message || error) };
  }
}

// --- GitHub: las mismas reglas que select_github_asset_url ------------------

function architectureScore(name) {
  const lower = name.toLowerCase();
  if (["x86_64", "x86-64", "x64", "amd64", "win64", "64-bit", "64bit"].some((m) => lower.includes(m))) return 300;
  if (["arm64", "aarch64", "arm32", "_arm", "-arm"].some((m) => lower.includes(m))) return -1000;
  const bare = lower.replace(/\.(exe|msi)$/, "");
  if (["win32", "x32", "x86", "i386", "ia32", "32-bit", "32bit", "_32", "-32"].some((m) => lower.includes(m)) || bare.endsWith("32")) {
    return -500;
  }
  return 0;
}

// Iterator::max_by_key de Rust se queda con el ultimo de los empatados.
function maxBy(items, score) {
  let best;
  for (const item of items) if (best === undefined || score(item) >= score(best)) best = item;
  return best;
}

function bestX64(assets) {
  const usable = assets.filter((asset) => architectureScore(asset.name) >= 0);
  return maxBy(usable.length ? usable : assets, (asset) => architectureScore(asset.name));
}

const archiveExtension = (lower) => [".zip", ".7z", ".rar"].some((ext) => lower.endsWith(ext));
const anotherSystem = (lower) => ["linux", "macos", "darwin", "osx"].some((m) => lower.includes(m));

function isDirectSetup(name) {
  const lower = name.toLowerCase();
  const hint = ["setup", "installer", "install", "win64", "x64", "amd64"].some((m) => lower.includes(m));
  const exec = [".exe", ".msi", ".msix", ".msixbundle"].some((ext) => lower.endsWith(ext));
  return (exec || archiveExtension(lower)) && (exec || hint)
    && !lower.includes("source") && !lower.includes("archive") && !anotherSystem(lower);
}

function isArchive(name) {
  const lower = name.toLowerCase();
  return archiveExtension(lower)
    && !["source", "archive", "repo"].some((m) => lower.includes(m)) && !anotherSystem(lower);
}

function selectAsset(assets, pattern) {
  if (pattern) {
    const hit = bestX64(assets.filter((asset) => wildmatch(pattern, asset.name)));
    if (hit) return hit;
  }
  return bestX64(assets.filter((asset) => isDirectSetup(asset.name)))
    || bestX64(assets.filter((asset) => isArchive(asset.name)));
}

// Lo que la tienda no puede instalar en Windows x64 aunque se descargue bien.
function foreignAsset(name) {
  const lower = name.toLowerCase();
  if (/\.(tar\.(gz|xz|bz2|zst)|tgz|dmg|pkg|deb|rpm|appimage|apk|flatpak|snap)$/.test(lower)) return "no es un paquete de Windows";
  if (/(macos|macosx|darwin|osx|linux)/.test(lower)) return "es de otro sistema operativo";
  if (architectureScore(name) < 0) return "no es de 64 bits x64";
  return null;
}

const releaseCache = new Map();

// La web de GitHub no gasta la cuota de 60 consultas/hora de la API.
async function webRelease(repo, tag) {
  const key = `${repo}@${tag || "latest"}`;
  if (releaseCache.has(key)) return releaseCache.get(key);
  const pending = (async () => {
    let resolvedTag = tag;
    if (!resolvedTag) {
      const latest = await fetchWithTimeout(`https://github.com/${repo}/releases/latest`);
      await latest.body?.cancel();
      if (!latest.ok) throw new Error(`releases/latest respondio ${latest.status}`);
      resolvedTag = latest.url.split("/releases/tag/")[1]?.split(/[?#]/)[0];
      if (!resolvedTag) throw new Error("el repositorio no tiene releases publicadas");
    }
    const page = await fetchWithTimeout(`https://github.com/${repo}/releases/expanded_assets/${resolvedTag}`);
    if (!page.ok) throw new Error(`expanded_assets respondio ${page.status}`);
    const html = await page.text();
    const assets = [...html.matchAll(/href="([^"]*\/releases\/download\/[^"]+)"/g)].map((match) => {
      const url = new URL(match[1].replaceAll("&amp;", "&"), "https://github.com").href;
      return { name: decodeURIComponent(url.split("/").pop()), url };
    });
    return { tag: decodeURIComponent(resolvedTag), assets };
  })();
  releaseCache.set(key, pending);
  return pending;
}

async function apiJson(path) {
  const response = await fetchWithTimeout(`https://api.github.com/${path}`, {
    headers: { accept: "application/vnd.github.v3+json" },
  });
  if (!response.ok) throw new Error(`API de GitHub respondio ${response.status}`);
  return response.json();
}

async function resolveGithub(app) {
  const repo = app.github_repo;
  let release;
  if (app.asset_release_from_notes) {
    // Thorium: la descripcion de la ultima release remite a la que lleva los
    // instaladores (`linked_github_release`, la ultima URL de una etiqueta).
    // Sin cuota de la API, la descripcion se lee de la pagina de la release,
    // como hace `release_lookup_rescue` en la tienda.
    const body = await apiJson(`repos/${repo}/releases/latest`)
      .then((latest) => latest.body || "")
      .catch(async () => {
        const page = await fetchWithTimeout(`https://github.com/${repo}/releases/latest`);
        const html = page.ok ? await page.text() : "";
        return html.split('class="markdown-body')[1]?.split("</div>")[0] || "";
      });
    const links = [...body.matchAll(/github\.com\/([\w.-]+\/[\w.-]+)\/releases\/tag\/([^\s)\]"'<>&]+)/g)];
    const linked = links.at(-1);
    if (!linked) throw new Error("la descripcion no remite a otra release");
    release = await webRelease(linked[1], linked[2]);
    const asset = selectAsset(release.assets, app.asset_pattern);
    if (!asset) throw new Error(`la release enlazada ${linked[1]}@${linked[2]} no tiene el instalador`);
    return { tag: release.tag, asset };
  }
  release = await webRelease(repo);
  let asset = selectAsset(release.assets, app.asset_pattern);
  if (asset) return { tag: release.tag, asset };
  // Igual que el backend: si la ultima no trae nada para Windows, la mas
  // reciente de las 20 ultimas que si lo traiga.
  const releases = await apiJson(`repos/${repo}/releases?per_page=20`);
  for (const candidate of releases) {
    const assets = (candidate.assets || []).map((item) => ({ name: item.name, url: item.browser_download_url }));
    asset = selectAsset(assets, app.asset_pattern);
    if (asset) return { tag: candidate.tag_name, asset, olderRelease: true };
  }
  const names = release.assets.map((item) => item.name).join(", ");
  throw new Error(`ningun archivo casa con ${app.asset_pattern || "<automatico>"} en 20 releases (ultima: ${names || "sin archivos"})`);
}

// --- WinGet -----------------------------------------------------------------

async function wingetShow(app) {
  const source = app.winget_source || "winget";
  const { stdout, stderr } = await execFileAsync(
    "winget.exe",
    ["show", "--id", app.winget_id, "--exact", "--source", source, "--accept-source-agreements", "--disable-interactivity"],
    { encoding: "utf8", timeout: 60000, windowsHide: true, maxBuffer: 8 * 1024 * 1024 },
  ).catch((error) => ({ stdout: error.stdout || "", stderr: error.stderr || String(error.message) }));
  const output = `${stdout}\n${stderr}`;
  const field = (regex) => output.match(regex)?.[1]?.trim();
  return {
    found: /^(?:Encontrado|Found) /m.test(output),
    version: field(/^(?:Versi[oó]n|Version):\s*(.+)$/m),
    installerType: field(/(?:Tipo de instalador|Installer Type):\s*(.+)$/im),
    installerUrl: field(/(?:URL del instalador|URL de instalador|Installer Url):\s*(https?:\/\/\S+)/i),
    raw: output.trim().split(/\r?\n/).slice(-3).join(" | "),
  };
}

// --- Por ficha ----------------------------------------------------------------

async function checkDownload(url, label) {
  const result = await probe(url);
  const html = isHtml(result.contentType);
  return {
    label,
    url,
    ...result,
    ok: result.ok && !html,
    error: result.ok && html ? "la descarga es una pagina HTML" : result.error,
  };
}

async function audit({ key, app }) {
  const base = { id: key, name: app.name, source: app.source_type };
  const checks = [];
  const info = {};
  try {
    switch (app.source_type) {
      case "winget": {
        const show = await wingetShow(app);
        Object.assign(info, { version: show.version, installerType: show.installerType });
        if (!show.found) {
          checks.push({ label: "winget", ok: false, error: `WinGet no encuentra ${app.winget_id}: ${show.raw}` });
        } else if ((app.winget_source || "winget") === "msstore") {
          checks.push({ label: "winget", ok: true, url: `msstore:${app.winget_id}` });
        } else if (show.installerUrl) {
          checks.push(await checkDownload(show.installerUrl, "manifiesto"));
        } else {
          checks.push({ label: "winget", ok: false, error: "el manifiesto no expone URL de instalador" });
        }
        if (app.download_url) checks.push(await checkDownload(app.download_url, "download_url"));
        break;
      }
      case "github_release": {
        let resolved;
        try {
          resolved = await resolveGithub(app);
        } catch (error) {
          checks.push({ label: "release", ok: false, error: String(error.message || error) });
        }
        if (resolved) {
          Object.assign(info, { tag: resolved.tag, asset: resolved.asset.name, olderRelease: resolved.olderRelease });
          checks.push(await checkDownload(resolved.asset.url, "release"));
          // Que responda no basta: el respaldo automatico llego a elegir un
          // .tar.xz de macOS para Nim y el build de 32 bits de Rufus.
          const wrong = foreignAsset(resolved.asset.name);
          if (wrong) checks.push({ label: "asset", ok: false, url: resolved.asset.url, error: `${resolved.asset.name}: ${wrong}` });
        }
        if (app.download_url) checks.push(await checkDownload(app.download_url, "download_url"));
        break;
      }
      case "wget":
      case "direct": {
        if (app.download_page && app.download_link_pattern) {
          const page = await pageText(app.download_page);
          const body = page.body;
          const links = [];
          for (const quote of ['"', "'"]) {
            body.split(quote).forEach((chunk, index) => {
              const value = chunk.trim();
              if (index % 2 === 1 && /^https?:\/\//i.test(value)) links.push(value);
            });
          }
          const link = links.find((candidate) => wildmatch(app.download_link_pattern, candidate));
          if (!page.ok) checks.push({ label: "download_page", ok: false, status: page.status, error: `la pagina respondio ${page.status}` });
          else if (!link) checks.push({ label: "download_page", ok: false, error: `la pagina no publica ningun enlace como ${app.download_link_pattern}` });
          else {
            info.pageLink = link;
            checks.push(await checkDownload(link, "download_page"));
          }
          if (app.download_url) checks.push(await checkDownload(app.download_url, "download_url"));
        } else if (app.download_url) {
          checks.push(await checkDownload(app.download_url, "download_url"));
        } else {
          checks.push({ label: "wget", ok: false, error: "sin download_url ni download_page" });
        }
        break;
      }
      case "techpowerup": {
        const page = await probe(`https://www.techpowerup.com/download/${app.techpowerup_slug}/`);
        checks.push({ label: "techpowerup", url: `https://www.techpowerup.com/download/${app.techpowerup_slug}/`, ...page });
        break;
      }
      case "webapp":
      case "web": {
        if (!app.web_url) checks.push({ label: "web_url", ok: false, error: "sin web_url" });
        else {
          const page = await probe(app.web_url);
          // Una web que rechaza a los robots (403/429) sigue abriendo en el
          // navegador del usuario: se avisa, pero no es un enlace roto.
          const blocked = [401, 403, 429, 503].includes(page.status);
          checks.push({ label: "web_url", url: app.web_url, ...page, ok: page.ok || blocked, note: blocked ? `responde ${page.status} a robots` : undefined });
        }
        break;
      }
      case "component": {
        const parent = app.component_of;
        checks.push({ label: "component_of", ok: catalogIds.has(parent), error: catalogIds.has(parent) ? undefined : `no existe la ficha ${parent}` });
        break;
      }
      default:
        checks.push({ label: app.source_type, ok: false, error: `source_type desconocido ${app.source_type}` });
    }
  } catch (error) {
    checks.push({ label: "auditoria", ok: false, error: String(error.message || error) });
  }
  // El respaldo `download_url` de una ficha github_release o winget no hace
  // falta si el origen principal responde, pero si existe tiene que valer.
  return { ...base, ...info, ok: checks.every((check) => check.ok), checks };
}

async function runPool(items, worker, limit) {
  const results = new Array(items.length);
  let next = 0;
  async function run() {
    while (next < items.length) {
      const index = next++;
      results[index] = await worker(items[index]);
    }
  }
  await Promise.all(Array.from({ length: Math.min(limit, items.length) }, run));
  return results;
}

function schemaFailures() {
  const failures = [];
  const ids = new Set();
  for (const [index, app] of catalog.entries()) {
    for (const field of ["id", "name", "source_type", "section", "description"]) {
      if (typeof app[field] !== "string" || !app[field].trim()) {
        failures.push({ id: app.id || `entry-${index + 1}`, error: `falta ${field}` });
      }
    }
    if (ids.has(app.id)) failures.push({ id: app.id, error: "id duplicado" });
    ids.add(app.id);
    const icon = app.icon_url || "";
    const local = icon.startsWith("assets/") ? `src/${icon}` : icon;
    if (!icon || /^https?:/i.test(icon) || !fs.existsSync(local)) {
      failures.push({ id: app.id, error: `icono local ausente: ${icon || "(sin icon_url)"}` });
    }
  }
  return failures;
}

(async () => {
  const selected = catalog.filter((app) => !only || only.includes(app.id)).flatMap(expand);
  const winget = selected.filter((item) => item.app.source_type === "winget");
  const others = selected.filter((item) => item.app.source_type !== "winget");
  const [wingetResults, otherResults] = await Promise.all([
    runPool(winget, audit, wingetConcurrency),
    runPool(others, audit, concurrency),
  ]);
  const byKey = new Map([...wingetResults, ...otherResults].map((result) => [result.id, result]));
  const results = selected.map((item) => byKey.get(item.key));
  const failures = results.filter((result) => !result.ok);
  const schema = only ? [] : schemaFailures();

  console.log(`Fichas comprobadas: ${results.length}`);
  console.log(`Descargables: ${results.length - failures.length}`);
  console.log(`Requieren atencion: ${failures.length}`);
  for (const result of failures) {
    for (const check of result.checks.filter((item) => !item.ok)) {
      console.log([result.id, check.label, check.status || "ERR", check.error || "", check.url || ""].filter(Boolean).join("\t"));
    }
  }
  for (const result of results) {
    for (const check of result.checks.filter((item) => item.ok && item.note)) {
      console.log(`${result.id}\taviso\t${check.note}\t${check.url}`);
    }
  }
  for (const failure of schema) console.log(`${failure.id}\tESQUEMA\t${failure.error}`);
  if (jsonOut) fs.writeFileSync(jsonOut, JSON.stringify(results, null, 2));
  process.exitCode = failures.length || schema.length ? 1 : 0;
})();
