// Builds the instruments and effects of the avTools web sketches as native CLAP plugins:
//
//   node plugins/build.mjs [plaits lxr six-sines fx fx/<name> ...] [--clean]     (default: all)
//
// From the sources of their browser ports (../browserSynthPorts, or $SYNTH_PORTS), which are only read
// (Six Sines and LXR also leave their own native libraries in their own build folders).
// Plugins and library.json go to plugins/out/, objects to plugins/.build/.
import { execFile, execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs";
import { availableParallelism, homedir } from "node:os";
import { basename, delimiter, dirname, isAbsolute, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
// Forward slashes, on Windows too: these also go through make and sh.
const ports = resolve(process.env.SYNTH_PORTS ?? resolve(here, "../../browserSynthPorts")).replaceAll("\\", "/");
const avTools = resolve(process.env.AVTOOLS ?? resolve(here, "../../avTools"));
const out = `${here}/out`;
const work = `${here}/.build`;
const mac = process.platform === "darwin";
const windows = process.platform === "win32";
const args = process.argv.slice(2);
if (args.includes("--clean")) rmSync(work, { recursive: true, force: true });
const wanted = args.filter((a) => !a.startsWith("--"));

// ---- compiling

// On Windows: clang and make of llvm-mingw (~/llvm-mingw, or $LLVM_MINGW), Git's sh, and Visual Studio's CMake and
// Ninja where there are no others. The CLAP interface is plain C, so a host built with MSVC loads the plugins.
if (windows) {
  const mingw = resolve(process.env.LLVM_MINGW ?? `${homedir()}/llvm-mingw`);
  if (!existsSync(`${mingw}/bin/clang++.exe`)) {
    console.error(`no llvm-mingw at ${mingw}: unpack a ucrt-x86_64 release of https://github.com/mstorsjo/llvm-mingw there, or set LLVM_MINGW`);
    process.exit(1);
  }
  const programs = process.env["ProgramFiles(x86)"] ?? "C:/Program Files (x86)";
  const vswhere = `${programs}/Microsoft Visual Studio/Installer/vswhere.exe`;
  const studio = existsSync(vswhere) ? execFileSync(vswhere, ["-latest", "-products", "*", "-property", "installationPath"], { encoding: "utf8" }).trim() : "";
  const tools = studio ? ["CMake/bin", "Ninja"].map((d) => `${studio}/Common7/IDE/CommonExtensions/Microsoft/CMake/${d}`) : [];
  const git = `${process.env.ProgramFiles ?? "C:/Program Files"}/Git/usr/bin`;
  // Maquina's makefile calls python3, which python.org's installer does not provide.
  const shims = `${work}/bin`;
  mkdirSync(shims, { recursive: true });
  writeFileSync(`${shims}/python3`, '#!/bin/sh\nexec python "$@"\n');
  process.env.PATH = [shims, `${mingw}/bin`, process.env.PATH, ...tools, git].join(delimiter);
}
const make = windows ? "mingw32-make" : "make";

const JOBS = Math.min(6, Math.max(1, availableParallelism() - 2));
let running = 0;
const waiting = [];
async function run(command, options = {}) {
  if (running >= JOBS) await new Promise((go) => waiting.push(go));
  running += 1;
  try {
    return await new Promise((done, fail) => execFile(command[0], command.slice(1), { maxBuffer: 1 << 28, ...options }, (error, stdout, stderr) =>
      error ? fail(new Error(`${command.slice(0, 1)} ${command.at(-1)}\n${stderr || stdout || error}`)) : done(stdout)));
  } finally {
    running -= 1;
    waiting.shift()?.();
  }
}

/** Some Command Line Tools installs only ship libc++ inside the SDK. */
const sdk = mac ? ["-isystem", `${execFileSync("xcrun", ["--sdk", "macosx", "--show-sdk-path"], { encoding: "utf8" }).trim()}/usr/include/c++/v1`] : [];
const clapInclude = `-I${ports}/six-sines/libs/clap-libs/clap/include`;
const base = ["-O3", "-DNDEBUG", "-fPIC", "-fvisibility=hidden", ...(windows ? ["-D_USE_MATH_DEFINES"] : [])];
const cxx = (std, ...flags) => ["clang++", `-std=${std}`, ...base, ...sdk, ...flags];

const fresh = (target, line) => {
  if (!existsSync(target) || !existsSync(`${target}.cmd`) || !existsSync(`${target}.d`) || readFileSync(`${target}.cmd`, "utf8") !== line) return false;
  const built = statSync(target).mtimeMs;
  const inputs = readFileSync(`${target}.d`, "utf8").replace(/\\\r?\n/g, " ").replace(/^.*?:(?=\s)/, "").trim().split(/(?<!\\)\s+/).map((p) => p.replaceAll("\\ ", " "));
  return inputs.every((path) => existsSync(path) && statSync(path).mtimeMs <= built);
};
async function compile(dir, source, command) {
  const object = `${dir}/${basename(source)}.${createHash("md5").update(source).digest("hex").slice(0, 6)}.o`;
  const line = [...command, "-MMD", "-MF", `${object}.d`, "-o", object, "-c", source];
  if (!fresh(object, line.join(" "))) {
    await run(line);
    writeFileSync(`${object}.cmd`, line.join(" "));
  }
  return object;
}

/** Links a plugin; returns its path in out/. */
async function bundle(name, id, objects, libs = []) {
  const path = `${out}/${name}.clap`;
  rmSync(path, { recursive: true, force: true });
  const binary = mac ? `${path}/Contents/MacOS/${name}` : path;
  mkdirSync(dirname(binary), { recursive: true });
  await run(["clang++", mac ? "-bundle" : "-shared", ...(mac ? ["-Wl,-dead_strip"] : windows ? ["-static"] : ["-Wl,-Bsymbolic"]), ...objects, ...libs, "-o", binary]);
  if (mac) {
    writeFileSync(`${path}/Contents/Info.plist`, `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleName</key><string>${name}</string>
<key>CFBundleExecutable</key><string>${name}</string>
<key>CFBundleIdentifier</key><string>${id}</string>
<key>CFBundlePackageType</key><string>BNDL</string>
<key>CFBundleVersion</key><string>0.1.0</string>
</dict></plist>
`);
    writeFileSync(`${path}/Contents/PkgInfo`, "BNDL????");
    await run(["codesign", "--force", "--sign", "-", path]);
  }
  return `${name}.clap`;
}
const workDir = (name) => {
  const dir = `${work}/${name.replace("/", "-")}`;
  mkdirSync(dir, { recursive: true });
  return dir;
};
const shell = (dir) => compile(dir, `${here}/src/shell.cpp`, cxx("c++20", clapInclude));

// ---- the plugins

async function plaits() {
  const [dir, root] = [workDir("plaits"), `${ports}/eurorack`];
  const dsp = readdirSync(`${root}/plaits/dsp`, { recursive: true }).filter((f) => f.endsWith(".cc")).map((f) => `plaits/dsp/${f}`);
  const sources = [...dsp, "plaits/resources.cc", "stmlib/dsp/units.cc", "stmlib/utils/random.cc", ...["params", "synth", "facade"].map((f) => `plaits/browser/src/${f}.cc`)];
  const objects = await Promise.all([
    ...sources.map((s) => compile(dir, `${root}/${s}`, cxx("c++14", "-w", "-DTEST", "-DPLAITS_PORTABLE", "-include", "cstdio", `-I${root}`))),
    compile(dir, `${here}/src/plaits.cpp`, cxx("c++20", `-I${root}`)),
    shell(dir),
  ]);
  return { plaits: { path: await bundle("plaits", "org.avtools.plaits", objects), id: "org.avtools.plaits" } };
}

async function lxr() {
  const [dir, root] = [workDir("lxr"), `${ports}/maquina`];
  // The engine's C sources, through Maquina's own makefile.
  await run([make, "-s", `-j${JOBS}`, "-C", `${root}/drum02/engine`, ...(windows ? ["CC=clang", "AR=llvm-ar", "SHELL=sh"] : [])]);
  const includes = (await run(["sh", "-c", `printf 'include %s/drum02/engine/engine.mk\\nprint: ; @echo $(ENGINE_INCLUDES)\\n' "$1" | ${make} -s --no-print-directory -f - MAQUINA_ROOT="$1" print`, "sh", root])).trim().split(/\s+/);
  const flags = [`-I${root}/common`, `-I${root}/drum02/engine`, `-I${root}/drum02/browser/src`, ...includes];
  const objects = await Promise.all([
    ...[`${root}/drum02/engine/EngineHost.cpp`, `${root}/drum02/browser/src/lxr_api.cpp`].map((s) => compile(dir, s, cxx("gnu++17", "-w", ...flags))),
    compile(dir, `${here}/src/lxr.cpp`, cxx("gnu++20", ...flags)),
    shell(dir),
  ]);
  return { lxr: { path: await bundle("lxr", "org.avtools.lxr", objects, [`${root}/build/engine/libmaquinaengine.a`]), id: "org.avtools.lxr" } };
}

async function sixSines() {
  const [dir, root] = [workDir("six-sines"), `${ports}/six-sines`];
  // Beside the native build of ../run_push2_six_sines.sh, with its settings.
  const build = `${root}/target/push2-native`;
  if (!existsSync(`${build}/CMakeCache.txt`)) {
    const libcxx = mac ? [`-DCMAKE_CXX_FLAGS=${sdk.join(" ")}`, `-DCMAKE_OBJCXX_FLAGS=${sdk.join(" ")}`] : [];
    await run(["cmake", "-S", root, "-B", build, "-DCMAKE_BUILD_TYPE=Release", "-DCOPY_AFTER_BUILD=OFF", "-DBUILD_SINGLE_ONLY=ON", "-DCMAKE_EXPORT_NO_PACKAGE_REGISTRY=ON", ...libcxx,
      ...(windows ? ["-G", "Ninja", "-DCMAKE_C_COMPILER=clang", "-DCMAKE_CXX_COMPILER=clang++", "-DCMAKE_RC_COMPILER=llvm-windres"] : [])]);
  }
  await run(["cmake", "--build", build, "--target", "six-sines-headless", "--parallel", String(JOBS)]);
  const [adapter, clapShell] = await Promise.all([compile(dir, `${here}/src/six_sines.cpp`, cxx("c++20", clapInclude, `-I${root}/src`)), shell(dir)]);
  const infra = "libs/sst/sst-plugininfra";
  const libs = ["libsix-sines-headless.a", "libsix-sines-core.a", "libsix-sines-patches.a", `${infra}/libsst-plugininfra.a`, `${infra}/libversion_information.a`,
    ...["tinyxml/libtinyxml", "filesystem/libfilesystem", "miniz/libminiz", "strnatcmp/libstrnatcmp"].map((l) => `${infra}/libs/${l}.a`),
    "libs/libsamplerate/src/libsamplerate.a", "libs/libmts-esp-client.a", "libs/fmt/libfmt.a", "libs/pffft/libpffft.a"].map((l) => `${build}/${l}`).filter(existsSync);
  return { "six-sines": { path: await bundle("six-sines", "org.avtools.six-sines", [adapter, clapShell], [...libs, ...(mac ? ["-framework", "Foundation"] : windows ? ["-lole32", "-lshell32", "-luuid"] : ["-ldl"])]), id: "org.avtools.six-sines" } };
}

async function effect(name) {
  const dir = workDir(`fx/${name}`);
  const kit = `${ports}/fx-kit`;
  const source = `${kit}/effects/${name}`;
  const config = (await import(pathToFileURL(`${source}/fx.config.mjs`))).default;
  const { DEF, METERS = [] } = await import(pathToFileURL(`${source}/def.js`));
  for (const path of [config.upstream, ...(config.libs ?? []).map((l) => `lib/${l}`)])
    if (!existsSync(`${kit}/upstream/${path}/.git`)) throw new Error(`fx/${name}: not here: git -C ${kit} submodule update --init upstream/${path}`);
  const from = (path) => (isAbsolute(path) ? path : resolve(source, path));
  const write = (file, text) => {
    if (!existsSync(`${dir}/${file}`) || readFileSync(`${dir}/${file}`, "utf8") !== text) writeFileSync(`${dir}/${file}`, text);
    return `${dir}/${file}`;
  };
  const list = (items) => items.map((i) => `${i}, `).join("");
  // As fx-kit's own build makes it.
  write("fx_params.hpp", `#pragma once
namespace fx::P {
enum : int { ${list(DEF.params.map((p) => p.key))}count };
inline constexpr double defaults[count + 1] = { ${list(DEF.params.map((p) => p.def))}0 };
enum : int { ${list(METERS.map((m) => `meter_${m}`))}meterCount };
}
`);
  const id = `org.avtools.fx.${name}`;
  write("fx_info.hpp", `#pragma once
#define FX_ID ${JSON.stringify(id)}
#define FX_TITLE ${JSON.stringify(DEF.title ?? name)}
#define FX_SIDECHAIN ${Boolean(DEF.sidechain)}
#define FX_METERS ${METERS.length}
struct FxParam { const char* name; double min, max, def; bool stepped; };
inline constexpr FxParam fxParams[] = {
${DEF.params.map((p) => `  {${JSON.stringify(p.name)}, ${p.min}, ${p.max}, ${p.def}, ${p.choices !== undefined || p.step !== undefined}},`).join("\n")}
};
`);
  // Some use <algorithm> without including it, which newer libc++s do not forgive; some use SSE4.1.
  // In the browser an effect goes with its page, so it has no destructor: added where its type is known.
  const exporting = config.sources.findIndex((path) => /^\s*FX_EXPORT\(/m.test(readFileSync(from(path), "utf8")));
  const main = write("main.cpp", `#include ${JSON.stringify(from(config.sources[exporting]))}
extern "C" void fx_destroy(FxHost* h) {
  delete[] h->bytes;
  h->~FxHost();
  ::operator delete(h, std::align_val_t(alignof(FxHost)));
}
`);
  const shared = [...base, ...(process.arch === "x64" ? ["-msse4.1"] : []), "-fno-math-errno", "-w", `-I${dir}`, `-I${kit}/include`, `-I${source}`, ...(config.include ?? []).map((i) => `-I${from(i)}`),
    ...(config.define ?? []).map((d) => `-D${d}`), ...(config.flags ?? [])];
  const objects = await Promise.all([
    ...config.sources.map((path, i) => path.endsWith(".c")
      ? compile(dir, from(path), ["clang", ...shared, `-std=${config.cStd ?? "gnu11"}`])
      : compile(dir, i === exporting ? main : from(path), ["clang++", ...sdk, ...shared, "-include", "algorithm", `-std=${config.std ?? "gnu++20"}`, "-fno-exceptions", "-fno-rtti", ...(config.cxxflags ?? [])])),
    compile(dir, `${here}/src/fx.cpp`, cxx("c++20", `-I${dir}`)),
    shell(dir),
  ]);
  const params = Object.fromEntries(DEF.params.map((p, i) => [p.key, i]));
  return { [`fx/${name}`]: { path: await bundle(`fx-${name}`, id, objects), id, params } };
}

const effects = existsSync(`${ports}/fx-kit/effects`) ? readdirSync(`${ports}/fx-kit/effects`).filter((n) => existsSync(`${ports}/fx-kit/effects/${n}/fx.config.mjs`)) : [];
const targets = { plaits, lxr, "six-sines": sixSines, ...Object.fromEntries(effects.map((n) => [`fx/${n}`, () => effect(n)])) };
const names = wanted.length ? wanted.flatMap((n) => (n === "fx" ? effects.map((e) => `fx/${e}`) : [n])) : Object.keys(targets);
for (const name of names) if (!targets[name]) { console.error(`no target "${name}"; there are: fx ${Object.keys(targets).join(" ")}`); process.exit(2); }

mkdirSync(out, { recursive: true });
const failed = [];
const built = {};
await Promise.all(names.map(async (name) => {
  try {
    Object.assign(built, await targets[name]());
    console.log(`built ${name}`);
  } catch (error) {
    failed.push(name);
    console.error(`FAILED ${name}: ${String(error.message).slice(0, 4000)}`);
  }
}));
const file = `${out}/library.json`;
const library = existsSync(file) ? JSON.parse(readFileSync(file, "utf8")) : { plugins: {} };
Object.assign(library.plugins, built);
// Circuit Synth has a plugin of its own (avTools/packages/circuit-synth-clap/build.sh).
const circuit = `${avTools}/packages/circuit-synth-clap/target/bundle/Circuit Synth.clap`;
if (existsSync(circuit)) library.plugins.circuit = { path: circuit, id: "org.avtools.circuit-synth" };
else console.error("no Circuit Synth: run avTools/packages/circuit-synth-clap/build.sh, then this again");
library.plugins = Object.fromEntries(Object.entries(library.plugins).sort(([a], [b]) => a.localeCompare(b)));
writeFileSync(file, `${JSON.stringify(library, null, 1)}\n`);
if (failed.length) { console.error(`FAILED: ${failed.join(", ")}`); process.exit(1); }
