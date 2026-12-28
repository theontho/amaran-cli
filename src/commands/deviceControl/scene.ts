import chalk from 'chalk';
import type { Command } from 'commander';
import type { CommandDeps, CommandOptions } from '../../deviceControl/types.js';
import {
  addStandardOptions,
  commandCallbackResult,
  requireBleController,
  runBleJsonCommand,
  runControllerAction,
  runLibraryListCommand,
  runWithController,
} from '../cmdUtils.js';
import { parseFadeSeconds, parseTargetList } from '../parseUtils.js';

export function registerScene(program: Command, deps: CommandDeps) {
  const { asyncCommand } = deps;
  const scene = program.command('scene').description('Manage scenes');

  addStandardOptions(scene.command('list').description('List all saved scenes')).action(
    asyncCommand((options: CommandOptions) =>
      runLibraryListCommand(deps, options, (controller, cb) => controller.getSceneList(cb), {
        errorPrefix: 'Error getting scene list',
        emptyMessage: 'No scenes found',
        header: 'Saved Scenes:',
        fallbackIdKey: 'scene_id',
      })
    )
  );
  addStandardOptions(scene.command('show <id>').description('Show every stored fixture, fan and effect state')).action(
    asyncCommand((id: string, options: CommandOptions) =>
      runBleJsonCommand(deps, options, (ble, cb) => ble.getSaved('scenes', id, cb), true)
    )
  );

  addStandardOptions(
    scene
      .command('save <name>')
      .option('--targets <keys>', 'Comma-separated fixture keys/group IDs; defaults to all')
      .description('Save current state as a scene')
  ).action(asyncCommand(handleSceneSave(deps)));

  addStandardOptions(
    scene
      .command('recall <id>')
      .option('--fade <seconds>', 'Crossfade to a steady local BLE scene')
      .description('Recall a saved scene')
  ).action(asyncCommand(handleSceneRecall(deps)));

  addStandardOptions(scene.command('delete <id>').description('Delete a scene')).action(
    asyncCommand((id: string, options: CommandOptions) =>
      runControllerAction(
        deps,
        options,
        (controller, cb) => controller.deleteScene(id, cb),
        () => console.log(chalk.green(`Scene ${id} deleted successfully`)),
        'Error deleting scene'
      )
    )
  );

  addStandardOptions(
    scene
      .command('update <id>')
      .option('-n, --name <name>', 'New name for the scene')
      .option('--targets <keys>', 'Replace with these fixture keys/group IDs')
      .description('Update a scene')
  ).action(asyncCommand(handleSceneUpdate(deps)));
}

function handleSceneSave(deps: CommandDeps) {
  return async (name: string, options: CommandOptions) => {
    if (options.targets !== undefined) {
      const targets = parseTargetList(options.targets);
      await runBleJsonCommand(deps, options, (ble, cb) => ble.saveSaved('scenes', name, targets, cb), true);
      return;
    }
    await runControllerAction(
      deps,
      options,
      (controller, cb) => controller.saveScene(name, cb),
      (data) => {
        console.log(chalk.green(`Scene "${name}" saved successfully`));
        if (data) console.log('Data:', data);
      },
      'Error saving scene'
    );
  };
}

function handleSceneRecall(deps: CommandDeps) {
  return async (id: string, options: CommandOptions) => {
    if (options.fade !== undefined) {
      const seconds = parseFadeSeconds(options.fade);
      await runWithController(deps, options, async (controller) => {
        await commandCallbackResult((cb) => requireBleController(controller).transitionScene(id, seconds, cb));
        console.log(chalk.green(`Scene ${id} transition complete`));
      });
      return;
    }

    await runControllerAction(
      deps,
      options,
      (controller, cb) => controller.recallScene(id, cb),
      () => console.log(chalk.green(`Scene ${id} recalled successfully`)),
      'Error recalling scene'
    );
  };
}

function handleSceneUpdate(deps: CommandDeps) {
  return async (id: string, options: CommandOptions & { name?: string }) => {
    if (options.targets !== undefined) {
      const targets = parseTargetList(options.targets);
      await runBleJsonCommand(
        deps,
        options,
        (ble, cb) => ble.replaceSaved('scenes', id, options.name, targets, cb),
        true
      );
      return;
    }
    await runControllerAction(
      deps,
      options,
      (controller, cb) => controller.updateScene(id, options.name, cb),
      () => console.log(chalk.green(`Scene ${id} updated successfully`)),
      'Error updating scene'
    );
  };
}

export default registerScene;
