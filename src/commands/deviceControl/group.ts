import chalk from 'chalk';
import type { Command } from 'commander';
import type { CommandDeps, CommandOptions } from '../../deviceControl/types.js';
import { addStandardOptions, runBleJsonCommand, runControllerAction, runLibraryListCommand } from '../cmdUtils.js';
import { parseMeshGroupAddress } from '../parseUtils.js';

export function registerGroup(program: Command, deps: CommandDeps) {
  const { asyncCommand } = deps;
  const group = program.command('group').description('Manage device groups');
  addStandardOptions(
    group
      .command('native <id> <action>')
      .description('Enable, sync or disable verified native mesh subscriptions')
      .option('--address <address>', 'Unused mesh group address (decimal or 0xhex); otherwise allocated')
  ).action(
    asyncCommand(async (id: string, action: string, options: CommandOptions) => {
      if (!['enable', 'sync', 'disable'].includes(action)) throw new Error('Use enable, sync or disable');
      const address = parseMeshGroupAddress(options.address);
      await runBleJsonCommand(
        deps,
        options,
        (ble, cb) => ble.nativeGroup(id, action as 'enable' | 'sync' | 'disable', address, cb),
        true
      );
    })
  );

  addStandardOptions(group.command('list').description('List all groups')).action(
    asyncCommand((options: CommandOptions) =>
      runLibraryListCommand(deps, options, (controller, cb) => controller.getGroupList(cb), {
        errorPrefix: 'Error getting group list',
        emptyMessage: 'No groups found',
        header: 'Groups:',
        fallbackIdKey: 'group_id',
      })
    )
  );
  addStandardOptions(
    group.command('show <id>').description('Show local membership and native subscription metadata')
  ).action(
    asyncCommand((id: string, options: CommandOptions) =>
      runBleJsonCommand(deps, options, (ble, cb) => ble.getGroup(id, cb), true)
    )
  );
  addStandardOptions(
    group.command('rename <id> <name>').description('Rename a local BLE group without changing membership')
  ).action(
    asyncCommand((id: string, name: string, options: CommandOptions) =>
      runBleJsonCommand(deps, options, (ble, cb) => ble.renameGroup(id, name, cb), true)
    )
  );

  addStandardOptions(group.command('create <name>').description('Create a new group')).action(
    asyncCommand((name: string, options: CommandOptions) =>
      runControllerAction(
        deps,
        options,
        (controller, cb) => controller.createGroup(name, cb),
        (data) => {
          console.log(chalk.green(`Group "${name}" created successfully`));
          if (data) console.log('Data:', data);
        },
        'Error creating group'
      )
    )
  );

  addStandardOptions(group.command('delete <id>').description('Delete a group')).action(
    asyncCommand((id: string, options: CommandOptions) =>
      runControllerAction(
        deps,
        options,
        (controller, cb) => controller.deleteGroup(id, cb),
        () => console.log(chalk.green(`Group ${id} deleted successfully`)),
        'Error deleting group'
      )
    )
  );

  addStandardOptions(group.command('add <group_id> <node_id>').description('Add a device to a group')).action(
    asyncCommand((groupId: string, nodeId: string, options: CommandOptions) =>
      runControllerAction(
        deps,
        options,
        (controller, cb) => controller.addToGroup(groupId, nodeId, cb),
        () => console.log(chalk.green(`Device ${nodeId} added to group ${groupId}`)),
        'Error adding device to group'
      )
    )
  );

  addStandardOptions(group.command('remove <group_id> <node_id>').description('Remove a device from a group')).action(
    asyncCommand((groupId: string, nodeId: string, options: CommandOptions) =>
      runControllerAction(
        deps,
        options,
        (controller, cb) => controller.removeFromGroup(groupId, nodeId, cb),
        () => console.log(chalk.green(`Device ${nodeId} removed from group ${groupId}`)),
        'Error removing device from group'
      )
    )
  );
}

export default registerGroup;
