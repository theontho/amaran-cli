import chalk from 'chalk';
import type { Command } from 'commander';
import { z } from 'zod';
import { numberInRange } from '../../ble/packets.js';
import BleHttpController from '../../deviceControl/bleHttpControl.js';
import type { CommandDeps, CommandOptions } from '../../deviceControl/types.js';
import {
  addStandardOptions,
  commandCallbackResult,
  getLightDevices,
  isBleHttpController,
  requireBleController,
  runDeviceAction,
  runJsonCommand,
} from '../cmdUtils.js';
import { parseStrictNumber } from '../parseUtils.js';

export function registerEffect(program: Command, deps: CommandDeps) {
  const effect = program
    .command('effect')
    .description('Native lighting effects (flashing effects should be used cautiously)');
  addStandardOptions(
    effect
      .command('trigger <device>')
      .alias('retrigger')
      .description('Send one native trigger request; fixture event acknowledgement is unavailable')
  ).action(
    deps.asyncCommand(async (deviceQuery: string, options: CommandOptions) => {
      await runDeviceAction(
        { deps, options, deviceQuery, actionName: 'request effect trigger' },
        async (device, controller) => {
          await commandCallbackResult((cb) =>
            requireBleController(controller).triggerEffect(device.node_id as string, cb)
          );
        },
        async (controller) => {
          await commandCallbackResult((cb) =>
            requireBleController(controller).batch('all', 'effect-trigger', {}, false, cb)
          );
        }
      );
      console.log(
        'Trigger request sent; settings readback verified. Physical trigger event is not acknowledged by the fixture.'
      );
    })
  );
  addStandardOptions(effect.command('list').description('List native effects; availability varies by fixture')).action(
    deps.asyncCommand((options: CommandOptions) =>
      runJsonCommand(deps, options, (controller, callback) => controller.getSystemEffectList(callback))
    )
  );
  addStandardOptions(
    effect
      .command('set <device> <effect_type>')
      .description('Start a native effect, optionally setting brightness in percent')
      .option('-i, --intensity <percent>', 'Brightness 0-100; omitted preserves current output')
  ).action(
    deps.asyncCommand(async (deviceQuery: string, name: string, options: CommandOptions) => {
      const intensity =
        options.intensity === undefined
          ? undefined
          : numberInRange(parseStrictNumber(String(options.intensity), 'brightness'), 'brightness', 0, 100) * 10;
      await runDeviceAction(
        { deps, options, deviceQuery, actionName: `set ${name}` },
        async (device, controller) => {
          await commandCallbackResult((callback) =>
            controller.setSystemEffect(device.node_id as string, name, intensity, callback)
          );
        },
        async (controller) => {
          await commandCallbackResult((callback) => controller.setSystemEffectForAllLights(name, intensity, callback));
        }
      );
      console.log(chalk.green(`Effect ${name} set on ${deviceQuery}`));
    })
  );
  addStandardOptions(
    effect
      .command('custom <device> <effect_name>')
      .description('Start a native effect with validated effect-specific parameters')
      .option(
        '--params <json>',
        'Effect parameters: brightness, frequency, speed, trigger, kelvin, gm, palette, hue, saturation',
        '{}'
      )
  ).action(
    deps.asyncCommand(async (deviceQuery: string, name: string, options: CommandOptions) => {
      const args = z.record(z.unknown()).parse(JSON.parse(String(options.params)));
      await runDeviceAction(
        { deps, options, deviceQuery, actionName: `set ${name}` },
        async (device, controller) => {
          await commandCallbackResult((callback) =>
            controller.setEffect(device.node_id as string, name, args, callback)
          );
        },
        async (controller) => {
          await commandCallbackResult((callback) =>
            requireBleController(controller).batch('all', 'effect', { ...args, name }, false, callback)
          );
        }
      );
      console.log(chalk.green(`Effect ${name} applied to ${deviceQuery}`));
    })
  );
  addStandardOptions(
    effect
      .command('animation-speed <device> <value>')
      .description('Set native animation speed (0-10) for lightning, faulty-bulb or pulsing')
  ).action(
    deps.asyncCommand(async (deviceQuery: string, value: string, options: CommandOptions) => {
      const speed = numberInRange(parseStrictNumber(value, 'animation speed'), 'animation speed', 0, 10);
      await runDeviceAction(
        { deps, options, deviceQuery, actionName: 'set effect animation speed' },
        async (device, controller) => {
          await commandCallbackResult((callback) =>
            requireBleController(controller).setEffectAnimationSpeed(device.node_id as string, speed, callback)
          );
        },
        async (controller) => {
          const ble = requireBleController(controller);
          if (ble.getInitialHealth()?.features?.batch) {
            await commandCallbackResult((callback) =>
              ble.batch('all', 'effect-animation-speed', { value: speed }, false, callback)
            );
            return;
          }
          const lights = getLightDevices(controller.getDevices()).filter((light) => Boolean(light.node_id));
          if (lights.length === 0) throw new Error('No lights available for effect animation speed');
          for (const light of lights)
            await commandCallbackResult((callback) =>
              ble.setEffectAnimationSpeed(light.node_id as string, speed, callback)
            );
        }
      );
      console.log(chalk.green(`Effect animation speed applied to ${deviceQuery}`));
    })
  );
  for (const control of ['speed', 'intensity', 'stop'] as const) {
    const command = effect
      .command(control === 'stop' ? 'stop <device>' : `${control} <device> <value>`)
      .description(
        control === 'stop'
          ? 'Restore pre-effect CCT/HSI, brightness and power (BLE)'
          : control === 'speed'
            ? 'Set native effect frequency (1-10)'
            : 'Set effect intensity (legacy API units 0-1000)'
      );
    const run = async (deviceQuery: string, value: string | undefined, options: CommandOptions) => {
      const number =
        control === 'stop'
          ? 0
          : numberInRange(
              parseStrictNumber(value ?? '', control),
              control,
              control === 'speed' ? 1 : 0,
              control === 'speed' ? 10 : 1000
            );
      const apply = async (id: string, controller: Parameters<typeof requireBleController>[0]) => {
        await commandCallbackResult((callback) =>
          control === 'stop'
            ? requireBleController(controller).stopEffect(id, callback)
            : control === 'speed'
              ? controller.setEffectSpeed(id, number, callback)
              : controller.setEffectIntensity(id, number, callback)
        );
      };
      await runDeviceAction(
        { deps, options, deviceQuery, actionName: `effect ${control}` },
        (device, controller) => apply(device.node_id as string, controller),
        async (controller) => {
          if (control === 'stop') {
            await commandCallbackResult((callback) =>
              requireBleController(controller).batch('all', 'effect-stop', {}, false, callback)
            );
            return;
          }
          if (
            (controller instanceof BleHttpController || isBleHttpController(controller)) &&
            controller.getInitialHealth()?.features?.batch
          ) {
            await commandCallbackResult((callback) =>
              controller.batch(
                'all',
                control === 'speed' ? 'effect-speed' : 'effect-intensity',
                { value: control === 'speed' ? number : number / 10 },
                false,
                callback
              )
            );
            return;
          }
          const lights = getLightDevices(controller.getDevices()).filter((light) => Boolean(light.node_id));
          if (lights.length === 0) throw new Error(`No lights available for effect ${control}`);
          for (const light of lights) await apply(light.node_id as string, controller);
        }
      );
      console.log(chalk.green(`Effect ${control} applied to ${deviceQuery}`));
    };
    if (control === 'stop')
      addStandardOptions(command).action(
        deps.asyncCommand((device: string, options: CommandOptions) => run(device, undefined, options))
      );
    else addStandardOptions(command).action(deps.asyncCommand(run));
  }
}

export default registerEffect;
