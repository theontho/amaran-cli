import chalk from 'chalk';
import type { Command } from 'commander';
import type { CommandDeps, CommandOptions, Device } from '../../deviceControl/types.js';
import {
  addStandardOptions,
  commandCallbackResult,
  requireBleController,
  runBleJsonCommand,
  runDeviceAction,
  runLibraryListCommand,
  runWithController,
} from '../cmdUtils.js';
import { parseFadeSeconds } from '../parseUtils.js';

export function registerPreset(program: Command, deps: CommandDeps) {
  const { asyncCommand } = deps;
  const preset = program.command('preset').description('Manage and recall presets');
  addStandardOptions(
    preset
      .command('update <id>')
      .option('--name <name>', 'New name')
      .description('Replace a local preset with its fixture current state')
  ).action(
    asyncCommand((id: string, options: CommandOptions) => {
      const name = typeof options.name === 'string' ? options.name : undefined;
      return runBleJsonCommand(deps, options, (ble, cb) => ble.updateSaved('presets', id, name, cb), true);
    })
  );

  addStandardOptions(preset.command('list').description('List all available presets')).action(
    asyncCommand((options: CommandOptions) =>
      runLibraryListCommand(deps, options, (controller, cb) => controller.getPresetList(cb), {
        errorPrefix: 'Error getting preset list',
        header: 'Available Presets:',
        jsonOnly: true,
      })
    )
  );
  addStandardOptions(preset.command('show <id>').description('Show the stored fixture, fan and effect state')).action(
    asyncCommand((id: string, options: CommandOptions) =>
      runBleJsonCommand(deps, options, (ble, cb) => ble.getSaved('presets', id, cb), true)
    )
  );

  addStandardOptions(
    preset
      .command('recall <device> <preset_id>')
      .option('--fade <seconds>', 'Transition to a steady preset over 0.5-20 seconds')
      .description('Recall a preset on a device')
  ).action(asyncCommand(handlePresetRecall(deps)));

  addStandardOptions(
    preset
      .command('set <device> <preset_id>')
      .option('--fade <seconds>', 'Transition to a steady preset over 0.5-20 seconds')
      .description('Set a preset on a device (alias for recall)')
  ).action(asyncCommand(handlePresetRecall(deps)));
  addStandardOptions(
    preset.command('save <device> <name>').description('Save a single-fixture local BLE preset')
  ).action(
    asyncCommand(async (deviceQuery: string, name: string, options: CommandOptions) => {
      await runDeviceAction(
        { deps, options, deviceQuery, actionName: 'save preset' },
        async (device, controller) => {
          console.log(
            JSON.stringify(
              await commandCallbackResult((callback) =>
                requireBleController(controller).savePreset(device.node_id as string, name, callback)
              ),
              null,
              2
            )
          );
        },
        async () => {
          throw new Error('A preset stores one fixture; use scene save for all lights');
        }
      );
    })
  );
  addStandardOptions(preset.command('delete <id>').description('Delete a local BLE preset')).action(
    asyncCommand((id: string, options: CommandOptions) =>
      runWithController(deps, options, async (controller) => {
        await commandCallbackResult((callback) =>
          requireBleController(controller).deleteSaved('presets', id, callback)
        );
        console.log(`Preset ${id} deleted`);
      })
    )
  );
}

function handlePresetRecall(deps: CommandDeps) {
  return async (deviceQuery: string, presetId: string, options: CommandOptions) => {
    const seconds = options.fade === undefined ? undefined : parseFadeSeconds(options.fade);
    return runDeviceAction(
      {
        deps,
        options,
        deviceQuery,
        actionName: `recall preset ${presetId}`,
      },
      async (device: Device, controller) => {
        const nodeId = device.node_id as string;
        await commandCallbackResult((callback) =>
          seconds === undefined
            ? controller.recallPreset(nodeId, presetId, callback)
            : requireBleController(controller).recallSaved('presets', presetId, { target: nodeId, seconds }, callback)
        );
        console.log(
          chalk.green(
            `✓ Preset ${presetId} ${seconds === undefined ? 'recalled' : 'transitioned'} on ${
              device.device_name || 'device'
            }`
          )
        );
      },
      () => {
        throw new Error('Preset recall for "all" is not supported; use a saved scene');
      }
    );
  };
}

export default registerPreset;
