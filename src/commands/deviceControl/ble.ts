import { spawn } from 'node:child_process';
import { realpathSync } from 'node:fs';
import chalk from 'chalk';
import type { Command } from 'commander';
import { z } from 'zod';
import type { CommandDeps, CommandOptions } from '../../deviceControl/types.js';
import {
  addStandardOptions,
  commandCallbackResult,
  mapWithConcurrency,
  requireBleController,
  runDeviceAction,
} from '../cmdUtils.js';
import { registerPrograms } from './program.js';

export default function registerBle(program: Command, deps: CommandDeps): void {
  const { asyncCommand } = deps;
  const ble = program.command('ble').description('Direct Bluetooth Mesh setup and verified local daemon');
  registerPrograms(ble, deps);
  addStandardOptions(
    ble.command('health').description('Show daemon connectivity, feature flags and fixture capabilities')
  ).action(
    asyncCommand(async (options: CommandOptions) => {
      const controller = await deps.createController(options.url, options.clientId, options.debug, 'ble');
      try {
        const bleController = requireBleController(controller);
        const initial = bleController.getInitialHealth();
        const result = initial ? { data: initial } : await commandCallbackResult((cb) => bleController.getHealth(cb));
        console.log(JSON.stringify(result, null, 2));
      } finally {
        await controller.disconnect();
      }
    })
  );
  addStandardOptions(
    ble
      .command('wait-ready')
      .description('Wait until the BLE daemon has an authenticated mesh proxy connection')
      .option('--timeout <seconds>', 'Maximum wait in seconds (0-60)', '30')
  ).action(
    asyncCommand(async (options: CommandOptions) => {
      const seconds = Number(options.timeout ?? '30');
      if (!Number.isFinite(seconds) || seconds < 0 || seconds > 60)
        throw new Error('Timeout must be between 0 and 60 seconds');
      const controller = await deps.createController(options.url, options.clientId, options.debug, 'ble');
      try {
        const bleController = requireBleController(controller);
        const initial = bleController.getInitialHealth();
        const waitMs = Math.round(seconds * 1000);
        const result = (
          initial && (initial.connected === true || waitMs === 0)
            ? { data: initial }
            : await commandCallbackResult((cb) => bleController.waitReady(waitMs, cb))
        ) as { data?: { connected?: boolean; connection?: { lastError?: string } } };
        if (result.data?.connected !== true) {
          const reason = result.data?.connection?.lastError;
          throw new Error(`BLE daemon is not connected after waiting ${seconds}s${reason ? `: ${reason}` : ''}`);
        }
        console.log(JSON.stringify(result, null, 2));
      } finally {
        await controller.disconnect();
      }
    })
  );
  addStandardOptions(
    ble
      .command('circadian-tick')
      .description('Run one immediate circadian calculation and update cycle inside the daemon')
  ).action(
    asyncCommand(async (options: CommandOptions) => {
      const controller = await deps.createController(options.url, options.clientId, options.debug, 'ble');
      try {
        console.log(
          JSON.stringify(
            await commandCallbackResult((cb) => requireBleController(controller).triggerCircadianTick(cb)),
            null,
            2
          )
        );
      } finally {
        await controller.disconnect();
      }
    })
  );
  addStandardOptions(
    ble
      .command('disconnect <device>')
      .description('Mark a fixture disconnected (away) so polling, circadian and bulk commands skip it')
  ).action(
    asyncCommand(async (deviceQuery: string, options: CommandOptions) => {
      await runDeviceAction(
        { deps, options: { ...options, backend: 'ble' }, deviceQuery, actionName: 'disconnect fixture' },
        async (device, controller) => {
          if (device.device_type === 'ble-group')
            throw new Error('Disconnect applies to a single physical fixture, not a group');
          const id = device.node_id as string;
          const result = await commandCallbackResult((cb) => requireBleController(controller).disconnectLight(id, cb));
          if (options.json) {
            console.log(JSON.stringify(result, null, 2));
          } else {
            const label = device.device_name || device.name || id;
            console.log(chalk.green(`✓ ${label} (${id}) marked disconnected (away)`));
          }
        },
        async () => {
          throw new Error('Specify a single fixture to disconnect');
        }
      );
    })
  );
  addStandardOptions(
    ble
      .command('reconnect <device>')
      .description('Reconnect a previously disconnected fixture (verifies live BLE readback unless --force is set)')
      .option('--force', 'Reconnect without verifying live BLE readback')
  ).action(
    asyncCommand(async (deviceQuery: string, options: CommandOptions) => {
      await runDeviceAction(
        { deps, options: { ...options, backend: 'ble' }, deviceQuery, actionName: 'reconnect fixture' },
        async (device, controller) => {
          if (device.device_type === 'ble-group')
            throw new Error('Reconnect applies to a single physical fixture, not a group');
          const id = device.node_id as string;
          const force = options.force === true;
          const result = await commandCallbackResult((cb) =>
            requireBleController(controller).reconnectLight(id, force, cb)
          );
          if (options.json) {
            console.log(JSON.stringify(result, null, 2));
          } else {
            const label = device.device_name || device.name || id;
            const suffix = force ? 'reconnected (forced; live BLE check skipped)' : 'reconnected (verified over BLE)';
            console.log(chalk.green(`✓ ${label} (${id}) ${suffix}`));
          }
        },
        async () => {
          throw new Error('Specify a single fixture to reconnect');
        }
      );
    })
  );
  addStandardOptions(
    ble
      .command('dashboard')
      .description('Print or open the local direct-BLE web dashboard')
      .option('--open', 'Open the dashboard in the default browser')
  ).action(
    asyncCommand(async (options: CommandOptions) => {
      const controller = await deps.createController(options.url, options.clientId, options.debug, 'ble');
      try {
        const bleController = requireBleController(controller);
        if (!bleController.getInitialHealth()) {
          await commandCallbackResult((cb) => bleController.getHealth(cb));
        }
      } finally {
        await controller.disconnect();
      }
      const configured = deps.loadConfig?.();
      const baseUrl = String(options.url || configured?.bleUrl || 'http://localhost:2708').replace(/\/+$/, '');
      const url = `${baseUrl}/dashboard`;
      if (options.open === true) {
        const command =
          process.platform === 'darwin' ? 'open' : process.platform === 'win32' ? 'explorer.exe' : 'xdg-open';
        spawn(command, [url], { detached: true, stdio: 'ignore' }).unref();
      }
      console.log(url);
    })
  );
  addStandardOptions(
    ble
      .command('import-desktop <database>')
      .description('Preview or import Desktop effect presets, quickshots, and workspace groups; never applies lighting')
      .option('--apply', 'Apply the validated import plan')
      .option('--replace', 'Allow replacement of previously imported records')
      .option('--allow-partial', 'Explicitly import valid entries despite reported unsupported records')
      .option('--prefix <prefix>', 'Imported record name prefix', 'Desktop')
  ).action(
    asyncCommand(async (database: string, options: CommandOptions) => {
      const controller = await deps.createController(options.url, options.clientId, options.debug, 'ble');
      try {
        console.log(
          JSON.stringify(
            await commandCallbackResult((cb) =>
              requireBleController(controller).importDesktop(
                realpathSync(database),
                {
                  apply: options.apply === true,
                  replace: options.replace === true,
                  allowPartial: options.allowPartial === true,
                  prefix: String(options.prefix),
                },
                cb
              )
            ),
            null,
            2
          )
        );
      } finally {
        await controller.disconnect();
      }
    })
  );
  const mesh = ble.command('mesh').description('Native mesh configuration (no OTA or key rotation)');
  addStandardOptions(
    mesh
      .command('discover')
      .description('Read-only scan for unprovisioned Mesh devices; does not pair or reset anything')
  ).action(
    asyncCommand(async (options: CommandOptions) => {
      const controller = await deps.createController(options.url, options.clientId, options.debug, 'ble');
      try {
        console.log(
          JSON.stringify(
            await commandCallbackResult((cb) => requireBleController(controller).discoverUnprovisioned(cb)),
            null,
            2
          )
        );
      } finally {
        await controller.disconnect();
      }
    })
  );
  addStandardOptions(
    mesh.command('inspect').description('Read live composition, app bindings, subscriptions and key-refresh phase')
  ).action(
    asyncCommand(async (options: CommandOptions) => {
      const controller = await deps.createController(options.url, options.clientId, options.debug, 'ble');
      try {
        console.log(
          JSON.stringify(await commandCallbackResult((cb) => requireBleController(controller).inspectMesh(cb)), null, 2)
        );
      } finally {
        await controller.disconnect();
      }
    })
  );
  addStandardOptions(
    mesh
      .command('import-keys <database>')
      .description('Import matching Device Keys privately after authenticated read-only verification')
  ).action(
    asyncCommand(async (database: string, options: CommandOptions) => {
      const controller = await deps.createController(options.url, options.clientId, options.debug, 'ble');
      try {
        console.log(
          JSON.stringify(
            await commandCallbackResult((cb) =>
              requireBleController(controller).importDeviceKeys(realpathSync(database), cb)
            ),
            null,
            2
          )
        );
      } finally {
        await controller.disconnect();
      }
    })
  );
  addStandardOptions(
    ble
      .command('transition <action> <seconds>')
      .description('Fade CCT, HSI or brightness; cross-mode fades pass through zero output')
      .option('--targets <keys>', 'Comma-separated fixture keys/group IDs or all', 'all')
      .option('--args <json>', 'Target settings (same arguments as the corresponding BLE action)', '{}')
  ).action(
    asyncCommand(async (action: string, seconds: string, options: CommandOptions) => {
      const controller = await deps.createController(options.url, options.clientId, options.debug, 'ble');
      try {
        const targets =
          options.targets === 'all'
            ? 'all'
            : String(options.targets)
                .split(',')
                .map((key) => key.trim());
        console.log(
          JSON.stringify(
            await commandCallbackResult((cb) =>
              requireBleController(controller).transition(
                targets,
                action,
                z.record(z.unknown()).parse(JSON.parse(String(options.args))),
                Number(seconds),
                cb
              )
            ),
            null,
            2
          )
        );
      } finally {
        await controller.disconnect();
      }
    })
  );
  addStandardOptions(
    ble
      .command('override <action>')
      .description('Hold, resume or inspect circadian control for selected fixtures')
      .option('--targets <keys>', 'Comma-separated fixture keys/group IDs or all', 'all')
      .option('--minutes <minutes>', 'Manual hold duration in minutes (1-525600) or "never" for no expiry', '30')
  ).action(
    asyncCommand(async (action: string, options: CommandOptions) => {
      if (!['hold', 'resume', 'status'].includes(action))
        throw new Error('Override action must be hold, resume or status');
      const controller = await deps.createController(options.url, options.clientId, options.debug, 'ble');
      try {
        const targets =
          options.targets === 'all'
            ? 'all'
            : String(options.targets)
                .split(',')
                .map((key) => key.trim());
        const rawMinutes = String(options.minutes ?? '')
          .trim()
          .toLowerCase();
        const isNever = ['never', 'none', 'indefinite', 'forever'].includes(rawMinutes);
        const minutes: number | 'never' | undefined =
          action === 'status' ? undefined : action === 'resume' ? 0 : isNever ? 'never' : Number(options.minutes);
        if (
          action === 'hold' &&
          minutes !== 'never' &&
          (minutes === undefined || !Number.isFinite(minutes) || minutes < 1 || minutes > 525_600)
        )
          throw new Error('Hold duration must be between 1 and 525600 minutes, or "never"');
        console.log(
          JSON.stringify(
            await commandCallbackResult((cb) => requireBleController(controller).overrides(targets, minutes, cb)),
            null,
            2
          )
        );
      } finally {
        await controller.disconnect();
      }
    })
  );
  addStandardOptions(
    ble
      .command('info [device]')
      .description('Read native firmware/protocol identifiers and reported product capabilities')
  ).action(
    asyncCommand(async (deviceQuery: string | undefined, options: CommandOptions) => {
      await runDeviceAction(
        { deps, options: { ...options, backend: 'ble' }, deviceQuery, actionName: 'read product information' },
        async (device, controller) => {
          console.log(
            JSON.stringify(
              await commandCallbackResult((cb) =>
                requireBleController(controller).getProductInfo(device.node_id as string, cb)
              ),
              null,
              2
            )
          );
        },
        async (controller) => {
          const ble = requireBleController(controller);
          const devices = controller
            .getDevices()
            .filter((item) => item.device_type === 'ble-light' && item.disconnected !== true);
          const infos = await mapWithConcurrency(devices, 6, (device) =>
            commandCallbackResult((cb) => ble.getProductInfo(device.node_id as string, cb))
          );
          for (let i = 0; i < devices.length; i++) {
            console.log(devices[i].node_id, JSON.stringify(infos[i], null, 2));
          }
        }
      );
    })
  );
  addStandardOptions(
    ble.command('gm <device> <value>').description('150c CCT tint: -100 magenta to +100 green, steps of 10')
  ).action(
    asyncCommand(async (deviceQuery: string, value: string, options: CommandOptions) => {
      await runDeviceAction(
        { deps, options: { ...options, backend: 'ble' }, deviceQuery, actionName: 'adjust G/M' },
        async (device, controller) => {
          console.log(
            JSON.stringify(
              await commandCallbackResult((callback) =>
                requireBleController(controller).setGM(device.node_id as string, Number(value), callback)
              ),
              null,
              2
            )
          );
        },
        async () => {
          throw new Error('Select the 150c; the 200x S fixtures do not support G/M');
        }
      );
    })
  );
  addStandardOptions(
    ble
      .command('batch <action>')
      .description('Prevalidated group control; explicit broadcast reaches the entire provisioned mesh')
      .option('--targets <keys>', 'Comma-separated fixture keys or all', 'all')
      .option('--args <json>', 'Action arguments; brightness is percent', '{}')
      .option('--broadcast', 'Use mesh-wide broadcast instead of burst unicast')
  ).action(
    asyncCommand(async (action: string, options: CommandOptions) => {
      const controller = await deps.createController(options.url, options.clientId, options.debug, 'ble');
      try {
        const targets =
          String(options.targets) === 'all'
            ? 'all'
            : String(options.targets)
                .split(',')
                .map((key) => key.trim());
        const args = z.record(z.unknown()).parse(JSON.parse(String(options.args)));
        console.log(
          JSON.stringify(
            await commandCallbackResult((callback) =>
              requireBleController(controller).batch(targets, action, args, options.broadcast === true, callback)
            ),
            null,
            2
          )
        );
      } finally {
        await controller.disconnect();
      }
    })
  );
  addStandardOptions(
    ble
      .command('fade <brightness> <seconds>')
      .description('Host-paced 0.5-20s brightness fade; preserves power state and verifies endpoints')
      .option('--targets <keys>', 'Comma-separated fixture keys or all', 'all')
  ).action(
    asyncCommand(async (brightness: string, seconds: string, options: CommandOptions) => {
      const controller = await deps.createController(options.url, options.clientId, options.debug, 'ble');
      try {
        const targets =
          String(options.targets) === 'all'
            ? 'all'
            : String(options.targets)
                .split(',')
                .map((key) => key.trim());
        console.log(
          JSON.stringify(
            await commandCallbackResult((callback) =>
              requireBleController(controller).fade(targets, Number(brightness), Number(seconds), callback)
            ),
            null,
            2
          )
        );
      } finally {
        await controller.disconnect();
      }
    })
  );
  addStandardOptions(
    ble
      .command('mqtt')
      .description('Bridge the local BLE daemon to MQTT with Home Assistant autodiscovery')
      .option('--broker <broker>', 'MQTT broker host[:port] or mqtt(s):// URL (or AMARAN_MQTT_BROKER)')
      .option('--username <user>', 'MQTT username (or AMARAN_MQTT_USERNAME)')
      .option('--password <pass>', 'MQTT password (or AMARAN_MQTT_PASSWORD)')
      .option('--mqtt-client-id <id>', 'MQTT client ID', 'amaran-cli')
      .option('--topic-prefix <prefix>', 'Base MQTT topic prefix', 'amaran')
      .option('--discovery-prefix <prefix>', 'Home Assistant MQTT discovery prefix', 'homeassistant')
      .option('--poll-seconds <seconds>', 'State poll interval in seconds', '10')
  ).action(
    asyncCommand(async (options: CommandOptions) => {
      const broker = (options.broker as string | undefined) || process.env.AMARAN_MQTT_BROKER;
      if (!broker) throw new Error('MQTT broker address is required (--broker or AMARAN_MQTT_BROKER)');
      const config = deps.loadConfig?.();
      const { runMqttBridge } = await import('../../ble/mqtt.js');
      await runMqttBridge({
        broker,
        username: (options.username as string | undefined) || process.env.AMARAN_MQTT_USERNAME,
        password: (options.password as string | undefined) || process.env.AMARAN_MQTT_PASSWORD,
        clientId: String(options.mqttClientId ?? 'amaran-cli'),
        topicPrefix: String(options.topicPrefix ?? 'amaran'),
        discoveryPrefix: String(options.discoveryPrefix ?? 'homeassistant'),
        pollSeconds: Number(options.pollSeconds ?? 10),
        bleUrl: options.url || config?.bleUrl || 'http://127.0.0.1:2708',
        bleApiKey: config?.bleApiKey,
      });
    })
  );
  ble
    .command('service <action>')
    .description(
      'Manage the user BLE daemon service (macOS launchd / Linux systemd): install, start, stop, status or uninstall'
    )
    .action(
      asyncCommand(async (action: string) => {
        const { manageBleService } = await import('../../ble/service.js');
        await manageBleService(action);
      })
    );
  ble
    .command('import <config>')
    .description('Import a private lights.json from the previous BLE project (once)')
    .option('--source <address>', 'Dedicated unused controller unicast address (never the desktop source)', '32766')
    .action(
      asyncCommand(async (config: string, options: { source: string }) => {
        const { importMesh } = await import('../../ble/setup.js');
        importMesh(config, Number(options.source));
      })
    );
  ble
    .command('serve')
    .description('Run a foreground, loopback-only BLE daemon; quit Amaran Desktop first')
    .option('--port <port>', 'Local HTTP port', '2708')
    .option('--dashboard-dir <dir>', 'Directory containing static dashboard files (overrides AMARAN_DASHBOARD_DIR)')
    .option('-d, --debug', 'Log authenticated protocol traffic (no mesh keys)')
    .action(
      asyncCommand(async (options: { port: string; dashboardDir?: string; debug?: boolean }) => {
        const port = Number(options.port);
        if (!Number.isInteger(port) || port < 1 || port > 65535)
          throw new Error('Port must be an integer from 1 to 65535');
        const { serveBle } = await import('../../ble/daemon.js');
        await serveBle(port, options.debug, options.dashboardDir);
      })
    );
}
