// 版本号的唯一来源是根目录的 version.json。
// 改完版本号后执行 `npm run version:sync`，`npm run build` 前也会自动同步一次。
// 同步范围：package.json、package-lock.json、Cargo.toml、tauri.conf.json、
// 关于页显示的版本、README 里的安装包文件名。
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const { version } = JSON.parse(readFileSync(join(root, "version.json"), "utf8"));
const v = typeof version === "string" ? version.trim() : "";

if (!/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(v)) {
  console.error(`version.json 里的版本号不合法：${version}`);
  process.exit(1);
}

function writeJson(rel, mutate) {
  const path = join(root, rel);
  const data = JSON.parse(readFileSync(path, "utf8"));
  mutate(data);
  writeFileSync(path, `${JSON.stringify(data, null, 2)}\n`);
  console.log(`~ ${rel}`);
}

function patch(rel, transform) {
  const path = join(root, rel);
  const before = readFileSync(path, "utf8");
  const after = transform(before);
  if (after !== before) {
    writeFileSync(path, after);
    console.log(`~ ${rel}`);
  }
}

writeJson("package.json", (data) => {
  data.version = v;
});

writeJson("package-lock.json", (data) => {
  data.version = v;
  if (data.packages?.[""]) data.packages[""].version = v;
});

writeJson("src-tauri/tauri.conf.json", (data) => {
  data.version = v;
});

// Cargo 的包版本不支持引用外部文件，只能靠脚本写入。
patch("src-tauri/Cargo.toml", (text) =>
  text.replace(/^version = "[^"]+"/m, `version = "${v}"`)
);

// 关于页的版本号：静态文案与 i18n 变量都要改。
patch("src/index.html", (text) =>
  text
    .replace(/(data-i18n-vars='\{"version":")[^"]+(")/, `$1${v}$2`)
    .replace(
      /(<p class="about-version"[^>]*>)版本 [^<]*(<\/p>)/,
      `$1版本 ${v} · 本地音视频$2`
    )
);

for (const rel of ["README.md", "README.zh.md"]) {
  patch(rel, (text) =>
    text.replace(/Maplefall_\d+\.\d+\.\d+_aarch64\.dmg/g, `Maplefall_${v}_aarch64.dmg`)
  );
}

console.log(`版本号已同步为 ${v}`);
