#!/usr/bin/env node

const { spawn, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");
const dotenv = require("dotenv");

const repoRoot = path.resolve(__dirname, "..");
// Check offline resources before invoking any development or release build.
const resourceCheck = spawnSync(process.execPath, [path.join(repoRoot, "src-tauri/resources/i18n/verify-resources.cjs")], { stdio: "inherit" });
if (resourceCheck.status !== 0) process.exit(resourceCheck.status || 1);
const envPath = path.join(repoRoot, ".env");
const tauriConfPath = path.join(repoRoot, "src-tauri", "tauri.conf.json");
const tauriBin = path.join(
  repoRoot,
  "node_modules",
  ".bin",
  process.platform === "win32" ? "tauri.cmd" : "tauri"
);
const localSigningUnlockScript = path.join(
  repoRoot,
  "scripts",
  "unlock-local-signing-keychain.zsh"
);

dotenv.config({
  path: envPath,
  override: false,
});

const localeRegion = process.env.SNACK_REGION || "domestic";
if (!["domestic", "global"].includes(localeRegion)) {
  throw new Error("SNACK_REGION must be domestic or global");
}
dotenv.config({ path: path.join(repoRoot, `.env.${localeRegion}`), override: false });
if (!["zh", "en"].includes(process.env.NEXT_PUBLIC_DEFAULT_LOCALE)) {
  throw new Error("NEXT_PUBLIC_DEFAULT_LOCALE must be zh or en");
}

const operationMap = {
  dev: { command: "dev", disableUpdater: true, localSigning: false },
  build: { command: "build", disableUpdater: false, localSigning: false },
  "build-local": { command: "build", disableUpdater: true, localSigning: true },
};

const inferEnvFromGitRef = () => {
  const ref = process.env.GITHUB_REF || "";
  const refName = process.env.GITHUB_REF_NAME || "";
  const refType = process.env.GITHUB_REF_TYPE || "";

  if (refType === "tag" || ref.startsWith("refs/tags/")) {
    return "prod";
  }

  if (refName === "test" || ref === "refs/heads/test") {
    return "qa";
  }

  if (refName === "prod" || ref === "refs/heads/prod") {
    return "prod";
  }

  return "prod";
};

const envValue = (name, fallback) => {
  const value = process.env[name]?.trim();
  return value || fallback;
};

const LOCAL_MACOS_SIGNING_IDENTITY = "Snack Record Local Code Signing";

const resolveMacosSigningIdentity = (useLocalSigning) => {
  if (process.platform !== "darwin") {
    return "";
  }

  const configuredIdentity =
    process.env.SNACK_MACOS_SIGNING_IDENTITY?.trim() ||
    process.env.APPLE_SIGNING_IDENTITY?.trim();
  if (configuredIdentity) {
    return configuredIdentity;
  }

  if (!useLocalSigning) {
    return "";
  }

  const unlockResult = spawnSync("/bin/zsh", [localSigningUnlockScript], {
    encoding: "utf8",
  });
  if (unlockResult.status !== 0) {
    const detail = unlockResult.stderr?.trim() || unlockResult.error?.message;
    console.error("Unable to unlock the managed local signing keychain.");
    if (detail) console.error(detail);
    return "";
  }

  const result = spawnSync("security", ["find-identity", "-v", "-p", "codesigning"], {
    encoding: "utf8",
  });

  if (
    result.status === 0 &&
    result.stdout.includes(`"${LOCAL_MACOS_SIGNING_IDENTITY}"`)
  ) {
    return LOCAL_MACOS_SIGNING_IDENTITY;
  }

  return "";
};

const updaterEndpointMap = {
  prod: envValue(
    "SNACK_PROD_UPDATER_ENDPOINT",
    "https://snack.mechlabs.cn/api/desktop-updates/update?currentVersion={{current_version}}&target={{target}}&arch={{arch}}",
  ),
  qa: envValue(
    "SNACK_QA_UPDATER_ENDPOINT",
    "https://qasnack.mechlabs.cn/api/desktop-updates/update?currentVersion={{current_version}}&target={{target}}&arch={{arch}}",
  ),
};

const operationName = process.argv[2];
const operation = operationMap[operationName];

if (!operation) {
  console.error("Usage: node scripts/index.cjs <dev|build|build-local> [qa|prod] [...tauriArgs]");
  process.exit(1);
}

// These tools are generated locally (git only tracks the resource directory).
if (["darwin", "win32"].includes(process.platform)) {
  const suffix = process.platform === "win32" ? ".exe" : "";
  const missing = ["ffmpeg", "ffprobe"].filter(name => {
    const tool = path.join(repoRoot, "src-tauri/resources/chat-video", name + suffix);
    return spawnSync(tool, ["-version"], { stdio: "ignore", timeout: 10000 }).status !== 0;
  });
  if (missing.length) {
    console.error(`Chat video tools missing or not executable: ${missing.join(", ")}. Run bash scripts/build-chat-video-runtime.sh (see README).`);
    if (operation.command === "build") process.exit(1);
  }
}

const args = process.argv.slice(3);
let targetEnv = (process.env.SNACK_ENV || inferEnvFromGitRef()).toLowerCase();

if (args[0] && !args[0].startsWith("-")) {
  targetEnv = args.shift().toLowerCase();
}

if (operation.localSigning && !args.includes("--debug") && !args.includes("-d")) {
  console.error("Local app builds must use --debug. Run npm run build:local.");
  process.exit(1);
}

const hasBundlesFlag = args.some(
  (arg) => arg === "--bundles" || arg === "-b" || arg.startsWith("--bundles=")
);
if (operation.localSigning && !hasBundlesFlag) {
  if (process.platform === "darwin") {
    args.push("--bundles", "app");
  } else if (process.platform === "win32") {
    args.push("--bundles", "nsis");
  }
}

if (!(targetEnv in updaterEndpointMap)) {
  console.error(`Unknown ${operation.command} environment: ${targetEnv}`);
  console.error(`Supported environments: ${Object.keys(updaterEndpointMap).join(", ")}`);
  process.exit(1);
}

const configuredHost = envValue("SNACK_HOST", "");
if (!configuredHost) {
  console.error("Missing SNACK_HOST. Set it in the command environment or the local .env file.");
  process.exit(1);
}

const normalizeFrontendUrl = (hostOrUrl) =>
  /^https?:\/\//i.test(hostOrUrl) ? hostOrUrl : `https://${hostOrUrl}`;
const frontendUrl = normalizeFrontendUrl(configuredHost);
const updaterEndpoint = operation.disableUpdater ? null : updaterEndpointMap[targetEnv];

try {
  const parsedFrontendUrl = new URL(frontendUrl);
  if (!["http:", "https:"].includes(parsedFrontendUrl.protocol)) {
    throw new Error(`unsupported protocol ${parsedFrontendUrl.protocol}`);
  }
} catch (error) {
  console.error(`Invalid frontend URL for ${targetEnv}: ${frontendUrl}`);
  console.error(error instanceof Error ? error.message : String(error));
  process.exit(1);
}

const normalizeUpdaterPubkey = (value) => {
  const pubkey = value?.trim();
  if (!pubkey) {
    return "";
  }

  const decodedPubkey = Buffer.from(pubkey, "base64").toString("utf8");
  if (decodedPubkey.startsWith("untrusted comment:")) {
    return pubkey;
  }

  if (pubkey.startsWith("untrusted comment:")) {
    return Buffer.from(pubkey, "utf8").toString("base64");
  }

  const barePubkey =
    decodedPubkey.startsWith("RW") && !decodedPubkey.includes("\n") ? decodedPubkey : pubkey;

  const minisignPubkey = barePubkey.includes("\n")
    ? barePubkey
    : `untrusted comment: minisign public key ${barePubkey.slice(0, 16)}\n${barePubkey}`;

  return Buffer.from(minisignPubkey, "utf8").toString("base64");
};

const updaterPubkey = normalizeUpdaterPubkey(
  process.env.TAURI_UPDATER_PUBKEY || process.env.TAURI_PUBLIC_KEY
);
const tauriConf = require(tauriConfPath);
const createUpdaterArtifacts =
  process.env.SNACK_CREATE_UPDATER_ARTIFACTS === "true" &&
  tauriConf.bundle?.createUpdaterArtifacts !== false;
const macosSigningIdentity = resolveMacosSigningIdentity(operation.localSigning);

if (operation.localSigning && process.platform === "darwin" && !macosSigningIdentity) {
  console.error(
    `Missing macOS signing identity "${LOCAL_MACOS_SIGNING_IDENTITY}". ` +
      "Set SNACK_MACOS_SIGNING_IDENTITY or install the managed local identity first."
  );
  process.exit(1);
}

if (operation.command === "build" && !operation.localSigning && !updaterPubkey) {
  console.error(
    "Missing TAURI_UPDATER_PUBKEY. Generate an updater keypair with `tauri signer generate`, then set the public key before building."
  );
  process.exit(1);
}

const tauriConfig = {
  build: {
    devUrl: frontendUrl,
    frontendDist: frontendUrl,
  },
  bundle: {
    createUpdaterArtifacts,
    ...(macosSigningIdentity
      ? { macOS: { signingIdentity: macosSigningIdentity } }
      : {}),
  },
  plugins: {
    updater: {
      endpoints: updaterEndpoint ? [updaterEndpoint] : [],
      ...(updaterPubkey ? { pubkey: updaterPubkey } : {}),
    },
  },
};

// Tauri reads productName while generating the native bundle, so this must be
// passed through the CLI config layer rather than TAURI_CONFIG. The bundle id
// stays unchanged to preserve local models and app data.
const localBuildConfig = operation.localSigning
  ? {
      ...tauriConfig,
      identifier: envValue("SNACK_LOCAL_IDENTIFIER", tauriConf.identifier),
      productName: envValue("SNACK_LOCAL_PRODUCT_NAME", "Snack local"),
    }
  : null;

// Passing inline JSON through a Windows .cmd shell strips the JSON quotes.
// Keep the config in a temporary file so local Windows bundles reach Tauri
// with valid JSON.
const localBuildConfigPath = localBuildConfig
  ? path.join(repoRoot, ".local-verification", "tauri.local.json")
  : null;
if (localBuildConfigPath) {
  fs.mkdirSync(path.dirname(localBuildConfigPath), { recursive: true });
  fs.writeFileSync(localBuildConfigPath, JSON.stringify(localBuildConfig), "utf8");
}

const childEnv = {
  ...process.env,
  TAURI_CONFIG: JSON.stringify(tauriConfig),
  TAURI_UPDATER_PUBKEY: updaterPubkey,
  SNACK_ENV: targetEnv,
  SNACK_FRONTEND_URL: frontendUrl,
};

const targetFlagIndex = args.findIndex((arg) => arg === "--target");
if (targetFlagIndex >= 0 && args[targetFlagIndex + 1]) {
  childEnv.SNACK_TARGET_TRIPLE = args[targetFlagIndex + 1];
}
const inlineTarget = args.find((arg) => arg.startsWith("--target="));
if (inlineTarget) {
  childEnv.SNACK_TARGET_TRIPLE = inlineTarget.slice("--target=".length);
}

if (macosSigningIdentity) {
  childEnv.APPLE_SIGNING_IDENTITY = macosSigningIdentity;
}

if (process.env.SNACK_DESKTOP_BASE_UA) {
  childEnv.SNACK_DESKTOP_BASE_UA = process.env.SNACK_DESKTOP_BASE_UA;
}

const child = spawn(
  tauriBin,
  [operation.command, ...args, ...(localBuildConfigPath ? ["--config", localBuildConfigPath] : [])],
  {
  cwd: repoRoot,
  stdio: "inherit",
  env: childEnv,
  shell: process.platform === "win32",
  },
);

child.on("exit", (code, signal) => {
  if (signal) {
    process.kill(process.pid, signal);
    return;
  }

  process.exit(code ?? 1);
});
