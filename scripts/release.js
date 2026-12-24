#!/usr/bin/env node
import { execFileSync, execSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import readline from 'node:readline';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const repoRoot = path.resolve(__dirname, '..');

const rl = readline.createInterface({
  input: process.stdin,
  output: process.stdout,
});

const askQuestion = (question) => new Promise((resolve) => rl.question(question, resolve));

const run = (command, args) => {
  console.log(`Running: ${[command, ...args].join(' ')}`);
  try {
    execFileSync(command, args, { cwd: repoRoot, stdio: 'inherit' });
  } catch {
    console.error(`Error executing command: ${command} ${args.join(' ')}`);
    process.exit(1);
  }
};

const verifyDashboardSync = () => {
  const sharedDir = path.join(repoRoot, 'dashboard');
  const rustDir = path.join(repoRoot, 'rust/crates/amaran-ble/dashboard');
  for (const name of ['dashboard.html', 'dashboard.css', 'dashboard.js', 'favicon.svg']) {
    const a = fs.readFileSync(path.join(sharedDir, name), 'utf8');
    const b = fs.readFileSync(path.join(rustDir, name), 'utf8');
    if (a !== b) {
      throw new Error(
        `Dashboard asset out of sync: dashboard/${name} differs from rust/crates/amaran-ble/dashboard/${name}`
      );
    }
  }
};

const updateCargoManifest = (newVersion) => {
  const cargoPath = path.join(repoRoot, 'rust/Cargo.toml');
  let cargoToml = fs.readFileSync(cargoPath, 'utf8');
  cargoToml = cargoToml.replace(/^(\[workspace\.package\][\s\S]*?^version\s*=\s*")[^"]+(")/m, `$1${newVersion}$2`);
  for (const crate of ['amaran-mesh', 'amaran-ble', 'amaran-circadian']) {
    cargoToml = cargoToml.replace(
      new RegExp(`^(${crate}\\s*=\\s*\\{[^}]*version\\s*=\\s*"=)[^"]+(")`, 'm'),
      `$1${newVersion}$2`
    );
  }
  fs.writeFileSync(cargoPath, cargoToml);
  console.log('Updated rust/Cargo.toml versions');
};

const updatePackageLock = (newVersion) => {
  const lockPath = path.join(repoRoot, 'package-lock.json');
  if (!fs.existsSync(lockPath)) return;
  const lock = JSON.parse(fs.readFileSync(lockPath, 'utf8'));
  lock.version = newVersion;
  if (lock.packages?.['']) {
    lock.packages[''].version = newVersion;
  }
  fs.writeFileSync(lockPath, `${JSON.stringify(lock, null, 2)}\n`);
  console.log('Updated package-lock.json version');
};

const updateChangelog = (version, releaseNotes) => {
  const changelogPath = path.join(repoRoot, 'docs/CHANGELOG.md');
  let changelog = '';

  try {
    changelog = fs.readFileSync(changelogPath, 'utf8');
  } catch {
    console.log('No existing CHANGELOG.md found, creating a new one.');
  }

  const today = new Date().toISOString().split('T')[0];
  const newEntry = `## [${version}] - ${today}\n\n${releaseNotes}\n\n`;

  fs.writeFileSync(changelogPath, newEntry + changelog);
  console.log('CHANGELOG.md has been updated');
};

const main = async () => {
  try {
    verifyDashboardSync();

    // Ensure we're on the main branch and up to date
    run('git', ['checkout', 'main']);
    run('git', ['pull', '--tags', 'origin', 'main']);

    // Get current version
    const packagePath = path.join(repoRoot, 'package.json');
    const packageJson = JSON.parse(fs.readFileSync(packagePath, 'utf8'));
    console.log(`Current version: ${packageJson.version}`);

    // Ask for new version
    const newVersion = (await askQuestion('Enter new version (e.g., 1.2.3): ')).trim();
    if (!/^\d+\.\d+\.\d+$/.test(newVersion)) {
      throw new Error('Version must be in format x.y.z');
    }

    // Ask for release notes
    console.log('\nEnter release notes (press Enter then Ctrl+D when done):');
    const lines = [];
    for await (const line of rl) {
      lines.push(line);
    }
    const releaseNotes = lines.join('\n').trim();

    if (!releaseNotes) {
      throw new Error('Release notes cannot be empty');
    }

    // Update Node.js and Rust workspace versions together
    packageJson.version = newVersion;
    fs.writeFileSync(packagePath, `${JSON.stringify(packageJson, null, 2)}\n`);
    console.log('Updated package.json version');

    updatePackageLock(newVersion);
    updateCargoManifest(newVersion);

    // Refresh rust/Cargo.lock with the new workspace package versions
    run('cargo', ['update', '--manifest-path', 'rust/Cargo.toml', '--workspace', '--offline']);

    // Update CHANGELOG.md
    updateChangelog(newVersion, releaseNotes);

    // Commit and tag
    run('git', ['add', 'package.json', 'package-lock.json', 'rust/Cargo.toml', 'rust/Cargo.lock', 'docs/CHANGELOG.md']);
    run('git', ['commit', '-m', `chore(release): v${newVersion}`]);
    run('git', ['tag', '-a', `v${newVersion}`, '-m', `v${newVersion}`]);

    // Push changes
    run('git', ['push', 'origin', 'main', '--tags']);

    // Create GitHub release using GitHub CLI if available (safe argv, no shell interpolation)
    try {
      execSync('command -v gh', { stdio: 'ignore' });
      run('gh', ['release', 'create', `v${newVersion}`, '--notes', releaseNotes]);
      console.log(`\nSuccessfully created release v${newVersion} on GitHub!`);
    } catch {
      console.warn('\nGitHub CLI not found or failed to create release.');
      console.log('Please create the release manually at: https://github.com/theontho/amaran-cli/releases/new');
    }

    console.log(`\nRelease v${newVersion} is ready to go!`);
    console.log('GitHub Actions will publish to npm, crates.io, and attach prebuilt Rust binaries.');
  } catch (error) {
    console.error('\nRelease failed:', error.message);
    process.exit(1);
  } finally {
    rl.close();
  }
};

main();
