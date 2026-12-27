import chalk from 'chalk';
import type { Command } from 'commander';
import type { CommandDeps, CommandOptions } from '../../deviceControl/types.js';
import {
  addStandardOptions,
  commandCallbackResult,
  requireBleController,
  runBleJsonCommand,
  runLibraryListCommand,
  runWithController,
} from '../cmdUtils.js';
import { parseFadeSeconds, parseOptionalTargetList } from '../parseUtils.js';

export function registerQuickshot(program: Command, deps: CommandDeps) {
  const { asyncCommand } = deps;
  const quickshot = program.command('quickshot').description('Manage quickshots');
  addStandardOptions(
    quickshot
      .command('update <id>')
      .option('--name <name>', 'New name')
      .option('--targets <keys>', 'Replace with these fixture keys/group IDs')
      .description('Replace a local quickshot with current fixture states')
  ).action(
    asyncCommand(async (id: string, options: CommandOptions) => {
      const targets = parseOptionalTargetList(options.targets);
      const name = typeof options.name === 'string' ? options.name : undefined;
      await runBleJsonCommand(
        deps,
        options,
        (ble, cb) =>
          targets === undefined
            ? ble.updateSaved('quickshots', id, name, cb)
            : ble.replaceSaved('quickshots', id, name, targets, cb),
        true
      );
    })
  );

  addStandardOptions(quickshot.command('list').description('List all available quickshots')).action(
    asyncCommand((options: CommandOptions) =>
      runLibraryListCommand(deps, options, (controller, cb) => controller.getQuickshotList(cb), {
        errorPrefix: 'Error getting quickshot list',
        emptyMessage: 'No quickshots found',
        header: 'Quickshots:',
        fallbackIdKey: 'quickshot_id',
      })
    )
  );
  addStandardOptions(
    quickshot.command('show <id>').description('Show every stored fixture, fan and effect state')
  ).action(
    asyncCommand((id: string, options: CommandOptions) =>
      runBleJsonCommand(deps, options, (ble, cb) => ble.getSaved('quickshots', id, cb), true)
    )
  );

  addStandardOptions(
    quickshot
      .command('set <id>')
      .option('--fade <seconds>', 'Transition to a steady quickshot over 0.5-20 seconds')
      .description('Apply a quickshot')
  ).action(asyncCommand(handleQuickshotSet(deps)));
  for (const action of ['save', 'delete'] as const) {
    const command = quickshot.command(`${action} <name-or-id>`).description(`${action} a local BLE quickshot`);
    if (action === 'save')
      command.option('--targets <keys>', 'Comma-separated fixture keys/group IDs; defaults to all');
    addStandardOptions(command).action(
      asyncCommand(async (value: string, options: CommandOptions) => {
        const targets = action === 'save' ? parseOptionalTargetList(options.targets) : undefined;
        await runBleJsonCommand(
          deps,
          options,
          (ble, cb) =>
            action === 'save'
              ? ble.saveSaved('quickshots', value, targets, cb)
              : ble.deleteSaved('quickshots', value, cb),
          true
        );
      })
    );
  }
}

function handleQuickshotSet(deps: CommandDeps) {
  return async (id: string, options: CommandOptions) => {
    const seconds = options.fade === undefined ? undefined : parseFadeSeconds(options.fade);
    await runWithController(deps, options, async (controller) => {
      await commandCallbackResult((callback) =>
        seconds === undefined
          ? controller.setQuickshot(id, callback)
          : requireBleController(controller).recallSaved('quickshots', id, { seconds }, callback)
      );
      console.log(chalk.green(`Quickshot ${id} ${seconds === undefined ? 'applied' : 'transitioned'} successfully`));
    });
  };
}

export default registerQuickshot;
