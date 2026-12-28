import { spawn } from 'node:child_process';
import * as fs from 'node:fs';
import * as path from 'node:path';
import { dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import chalk from 'chalk';
import type { Command } from 'commander';
import { CURVE_HELP_TEXT, DEFAULT_CURVE, DEFAULT_CURVE_TYPE } from '../../daylightSimulation/constants.js';
import type { CommandDeps, CommandOptions } from '../../deviceControl/types.js';
import { escapeXmlText, parseStrictInteger } from '../parseUtils.js';
import { parseCliNumberOrExit } from './scheduleHelpers.js';

const SERVICE_LABEL = 'com.hmmfn.amaran.circadian-service';

const __filename = fileURLToPath(import.meta.url);
const __dirname = dirname(__filename);

function requireHomeDir(): string {
  const homeDir = process.env.HOME;
  if (!homeDir) {
    console.error(chalk.red('HOME environment variable not set'));
    process.exit(1);
  }
  return homeDir;
}

function getLaunchAgentPaths() {
  const homeDir = requireHomeDir();
  return {
    homeDir,
    plistName: SERVICE_LABEL,
    plistPath: path.join(homeDir, 'Library', 'LaunchAgents', `${SERVICE_LABEL}.plist`),
    logPath: path.join(homeDir, 'Library', 'Logs', 'amaran-circadian-service.log'),
    errorLogPath: path.join(homeDir, 'Library', 'Logs', 'amaran-circadian-service-error.log'),
  };
}

const SERVICE_LOG_TAIL_BYTES = 64 * 1024;

/**
 * Read at most `maxBytes` from the end of a file, avoiding loading multi-megabyte logs
 * into memory just to display recent lines.
 */
export function readFileTail(filePath: string, maxBytes = SERVICE_LOG_TAIL_BYTES): string {
  const fd = fs.openSync(filePath, 'r');
  try {
    const { size } = fs.fstatSync(fd);
    if (size === 0 || maxBytes <= 0) return '';
    const bytesToRead = Math.min(size, maxBytes);
    const offset = size - bytesToRead;
    const buffer = Buffer.allocUnsafe(bytesToRead);
    let readTotal = 0;
    while (readTotal < bytesToRead) {
      const readNow = fs.readSync(fd, buffer, readTotal, bytesToRead - readTotal, offset + readTotal);
      if (readNow <= 0) break;
      readTotal += readNow;
    }
    const text = buffer.subarray(0, readTotal).toString('utf8');
    if (offset > 0) {
      const firstNewline = text.indexOf('\n');
      if (firstNewline !== -1) {
        return text.slice(firstNewline + 1);
      }
    }
    return text;
  } finally {
    fs.closeSync(fd);
  }
}

export function readLastLogLines(filePath: string, count = 3, maxBytes = SERVICE_LOG_TAIL_BYTES): string[] {
  const tail = readFileTail(filePath, maxBytes).trim();
  if (!tail) return [];
  return tail.split('\n').slice(-count);
}

export function registerService(program: Command, deps: CommandDeps) {
  const { asyncCommand } = deps;

  const serviceCommand = program
    .command('service')
    .description('Manage auto-cct circadian lighting background service');

  serviceCommand
    .command('install')
    .description('Install auto-cct as a circadian lighting background service (runs every minute)')
    .option('-i, --interval <seconds>', 'Interval in seconds (default: 60)', '60')
    .option('-C, --curve <curve>', `${CURVE_HELP_TEXT} (default: ${DEFAULT_CURVE})`, DEFAULT_CURVE)
    .action(asyncCommand(handleInstall));

  serviceCommand
    .command('uninstall')
    .description('Uninstall circadian lighting background service')
    .action(asyncCommand(handleUninstall));

  serviceCommand
    .command('status')
    .description('Check circadian lighting service status')
    .action(asyncCommand(handleStatus));

  serviceCommand
    .command('start')
    .description('Start circadian lighting service')
    .action(asyncCommand(() => controlService('start', 'started')));

  serviceCommand
    .command('stop')
    .description('Stop circadian lighting service')
    .action(asyncCommand(() => controlService('stop', 'stopped')));

  serviceCommand
    .command('logs')
    .description('Show circadian lighting service logs')
    .option('-f, --follow', 'Follow log output')
    .option('-e, --errors', 'Show error logs instead')
    .action(asyncCommand(handleLogs));
}

async function handleInstall(options: CommandOptions) {
  const { parseCurveType } = await import('../../daylightSimulation/cctUtil.js');

  const interval = parseCliNumberOrExit(options.interval ?? '60', 'Interval', parseStrictInteger);
  if (interval < 10) {
    console.error(chalk.red('Interval must be at least 10 seconds'));
    process.exit(1);
  }

  let curveType: string;
  if (options.curve) {
    try {
      curveType = parseCurveType(options.curve);
    } catch (error) {
      console.error(chalk.red((error as Error).message));
      process.exit(1);
    }
  } else {
    curveType = DEFAULT_CURVE_TYPE;
  }

  let cliPath: string | undefined;
  let isGlobal = false;

  try {
    const { stdout } = await runCommand('which', ['amaran-cli']);
    const globalPath = stdout.trim();
    if (globalPath && fs.existsSync(globalPath)) {
      cliPath = globalPath;
      isGlobal = true;
      console.log(chalk.blue(`✓ Detected global installation: ${cliPath}`));
    }
  } catch {
    // Fall back to the local build below when `which` exits non-zero or is unavailable.
  }

  if (!cliPath) {
    const projectDir = path.resolve(__dirname, '..', '..', '..');
    cliPath = path.join(projectDir, 'dist', 'cli.js');

    if (!fs.existsSync(cliPath)) {
      console.error(chalk.red('CLI not found. Please either:'));
      console.error(chalk.red('  1. Install globally: npm install -g .'));
      console.error(chalk.red('  2. Or build locally: npm run build'));
      process.exit(1);
    }
    console.log(chalk.blue(`✓ Using local development build: ${cliPath}`));
  }

  const { homeDir, plistName, plistPath, logPath, errorLogPath } = getLaunchAgentPaths();
  const logDir = path.join(homeDir, 'Library', 'Logs');
  const nodePath = process.execPath;

  fs.mkdirSync(logDir, { recursive: true });
  fs.mkdirSync(path.dirname(plistPath), { recursive: true });

  const escapedPlistName = escapeXmlText(plistName);
  const escapedNodePath = escapeXmlText(nodePath);
  const escapedCliPath = escapeXmlText(cliPath);
  const escapedCurveType = escapeXmlText(curveType);
  const escapedStdoutPath = escapeXmlText(logPath);
  const escapedStderrPath = escapeXmlText(errorLogPath);
  const escapedWorkingDirectory = escapeXmlText(path.dirname(path.dirname(cliPath)));

  const plistContent = `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>${escapedPlistName}</string>
    <key>ProgramArguments</key>
    <array>
        <string>${escapedNodePath}</string>
        <string>${escapedCliPath}</string>
        <string>auto-cct</string>
        <string>--backend</string>
        <string>ble</string>
        <string>--service-mode</string>
        <string>--curve</string>
        <string>${escapedCurveType}</string>
    </array>
    <key>StartInterval</key>
    <integer>${interval}</integer>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>StandardOutPath</key>
    <string>${escapedStdoutPath}</string>
    <key>StandardErrorPath</key>
    <string>${escapedStderrPath}</string>
    ${
      !isGlobal
        ? `<key>WorkingDirectory</key>
    <string>${escapedWorkingDirectory}</string>`
        : ''
    }
</dict>
</plist>`;

  try {
    fs.writeFileSync(plistPath, plistContent);
    console.log(chalk.green(`✓ Created service file: ${plistPath}`));

    await runCommand('launchctl', ['load', plistPath]);
    console.log(chalk.green(`✓ Circadian lighting service installed and started`));
    console.log(chalk.blue(`  Installation type: ${isGlobal ? 'Global' : 'Local development'}`));
    console.log(chalk.blue(`  CLI path: ${cliPath}`));
    console.log(chalk.blue(`  Running auto-cct every ${interval} seconds`));
    console.log(chalk.blue(`  Curve type: ${curveType}`));
    console.log(chalk.gray(`  Logs: ${logPath}`));
    console.log(chalk.gray(`  Errors: ${errorLogPath}`));
    appendServiceLog(`Service installed (${isGlobal ? 'global' : 'local'}) interval=${interval}s curve=${curveType}`);
  } catch (error) {
    const err = error as Error;
    console.error(chalk.red('Failed to install circadian lighting service:'), err.message);
    process.exit(1);
  }
}

async function handleUninstall() {
  const { plistPath } = getLaunchAgentPaths();

  try {
    if (fs.existsSync(plistPath)) {
      await runCommand('launchctl', ['unload', plistPath]);
      fs.unlinkSync(plistPath);
      console.log(chalk.green('✓ Circadian lighting service uninstalled successfully'));
      appendServiceLog('Service uninstalled');
    } else {
      console.log(chalk.yellow('Circadian lighting service not found (already uninstalled)'));
    }
  } catch (error) {
    const err = error as Error;
    console.error(chalk.red('Failed to uninstall circadian lighting service:'), err.message);
    process.exit(1);
  }
}

async function handleStatus() {
  const { plistName, plistPath, logPath, errorLogPath } = getLaunchAgentPaths();

  try {
    if (!fs.existsSync(plistPath)) {
      console.log(chalk.yellow('Circadian lighting service not installed'));
      return;
    }

    const { stdout } = await runCommand('launchctl', ['list']);
    const isLoaded = stdout.includes(plistName);

    console.log(chalk.blue('Circadian Lighting Service Status:'));
    console.log(`  Installed: ${chalk.green('✓')}`);
    console.log(`  Running: ${isLoaded ? chalk.green('✓') : chalk.red('✗')}`);
    console.log(`  Config: ${plistPath}`);

    const content = fs.readFileSync(plistPath, 'utf8');
    const match = content.match(
      /<key>ProgramArguments<\/key>\s*<array>\s*<string>.*?<\/string>\s*<string>(.*?)<\/string>/s
    );
    if (match?.[1]) {
      console.log(`  Path: ${match[1]}`);
    }

    if (fs.existsSync(logPath)) {
      const logStats = fs.statSync(logPath);
      console.log(`  Last run: ${logStats.mtime.toLocaleString()}`);

      const lastLines = readLastLogLines(logPath, 3);
      if (lastLines.length > 0 && lastLines[0]) {
        console.log(chalk.gray('  Recent output:'));
        for (const line of lastLines) {
          console.log(chalk.gray(`    ${line}`));
        }
      }
    }

    if (fs.existsSync(errorLogPath)) {
      const errorLines = readLastLogLines(errorLogPath, 3).filter((line) => line.trim());
      if (errorLines.length > 0) {
        console.log(chalk.red('  Recent errors:'));
        for (const line of errorLines) {
          console.log(chalk.red(`    ${line}`));
        }
      }
    }
  } catch (error) {
    const err = error as Error;
    console.error(chalk.red('Failed to check circadian lighting service status:'), err.message);
    process.exit(1);
  }
}

async function controlService(action: 'start' | 'stop', pastTense: string) {
  try {
    await runCommand('launchctl', [action, SERVICE_LABEL]);
    console.log(chalk.green(`✓ Circadian lighting service ${pastTense}`));
    appendServiceLog(`Service ${action} requested`);
  } catch (error) {
    const err = error as Error;
    console.error(chalk.red(`Failed to ${action} circadian lighting service:`), err.message);
    process.exit(1);
  }
}

async function handleLogs(options: CommandOptions) {
  const { homeDir } = getLaunchAgentPaths();
  const logFile = options.errors ? 'amaran-circadian-service-error.log' : 'amaran-circadian-service.log';
  const logPath = path.join(homeDir, 'Library', 'Logs', logFile);

  if (!fs.existsSync(logPath)) {
    console.log(chalk.yellow(`No ${options.errors ? 'error ' : ''}logs found`));
    return;
  }

  try {
    if (options.follow) {
      console.log(chalk.blue(`Following ${logFile}... (Ctrl+C to stop)`));
      await followLogFile(logPath);
    } else {
      const content = fs.readFileSync(logPath, 'utf8');
      console.log(content);
    }
  } catch (error) {
    const err = error as Error;
    console.error(chalk.red('Failed to read logs:'), err.message);
    process.exit(1);
  }
}

function followLogFile(logPath: string): Promise<void> {
  return new Promise((resolve, reject) => {
    const child = spawn('tail', ['-F', logPath], { stdio: 'inherit' });
    let settled = false;
    child.on('error', (error) => {
      if (settled) return;
      settled = true;
      reject(error);
    });
    child.on('close', (code) => {
      if (settled) return;
      settled = true;
      if (code === 0 || code === null) {
        resolve();
      } else {
        reject(new Error(`tail exited with code ${code}`));
      }
    });
  });
}

function appendServiceLog(message: string): void {
  const homeDir = process.env.HOME;
  if (!homeDir) {
    return;
  }
  const logDir = path.join(homeDir, 'Library', 'Logs');
  const logPath = path.join(logDir, 'amaran-circadian-service.log');
  try {
    if (!fs.existsSync(logDir)) {
      fs.mkdirSync(logDir, { recursive: true });
    }
    const timestamp = new Date().toISOString();
    fs.appendFileSync(logPath, `[${timestamp}] ${message}\n`);
  } catch (error) {
    const err = error as Error;
    console.error(chalk.red('Failed to write to service log:'), err.message);
  }
}

function runCommand(command: string, args: string[]): Promise<{ stdout: string; stderr: string }> {
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, { stdio: 'pipe' });
    let stdout = '';
    let stderr = '';
    let settled = false;

    child.stdout.on('data', (data) => {
      stdout += data.toString();
    });

    child.stderr.on('data', (data) => {
      stderr += data.toString();
    });

    child.on('error', (error) => {
      if (settled) return;
      settled = true;
      reject(error);
    });

    child.on('close', (code) => {
      if (settled) return;
      settled = true;
      if (code === 0) {
        resolve({ stdout, stderr });
      } else {
        reject(new Error(`Command failed with code ${code}: ${stderr}`));
      }
    });
  });
}

export default registerService;
