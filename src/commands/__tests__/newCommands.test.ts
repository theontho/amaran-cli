import { describe, expect, it } from 'vitest';
import { setupCliIntegrationSuite } from './commandTestHelpers.js';

describe('New CLI Commands Integration Tests', () => {
  const suite = setupCliIntegrationSuite(8091, 'test-cli-new');

  it('should list scenes', async () => {
    const { consoleSpy } = await suite.runCli(['scene', 'list']);

    expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('No scenes found'));
    expect(suite.server.getRecordedCommands()).toContainEqual(expect.objectContaining({ type: 'get_scene_list' }));
  });

  it('should save a scene', async () => {
    const { consoleSpy } = await suite.runCli(['scene', 'save', 'MyScene']);

    expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('Scene "MyScene" saved successfully'));
    expect(suite.server.getScenes()).toContainEqual({ id: 'scene-123', name: 'MyScene' });
  });

  it('should recall a scene', async () => {
    const { consoleSpy } = await suite.runCli(['scene', 'recall', 'scene-123']);

    expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('Scene scene-123 recalled successfully'));
    expect(suite.server.getRecordedCommands()).toContainEqual(
      expect.objectContaining({ type: 'recall_scene', args: { id: 'scene-123' } })
    );
  });

  it('should create a group', async () => {
    const { consoleSpy } = await suite.runCli(['group', 'create', 'A']);

    expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('Group "A" created successfully'));
    expect(suite.server.getGroups()).toContainEqual({ id: 'group-123', name: 'A', members: [] });
  });

  it('should set fan mode', async () => {
    const { consoleSpy } = await suite.runCli(['fan', 'mode', '400J5-F2C008', '1']);

    expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('Fan mode set to 1'));
    expect(suite.server.getDeviceState('400J5-F2C008')?.fan_mode).toBe(1);
  });

  it('should set effect', async () => {
    const { consoleSpy } = await suite.runCli(['effect', 'set', '400J5-F2C008', 'fire']);

    expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('Effect fire set'));
    expect(suite.server.getDeviceState('400J5-F2C008')).toMatchObject({
      work_mode: 'EFFECT',
      effect_type: 'fire',
    });
  });

  it('should update firmware only through the explicit desktop namespace', async () => {
    const { consoleSpy } = await suite.runCli(['desktop', 'firmware', 'update', '400J5-F2C008']);

    expect(consoleSpy).toHaveBeenCalledWith(
      expect.stringContaining('Firmware update started through Amaran Desktop:'),
      expect.objectContaining({ status: 'updating' })
    );
    expect(suite.server.getRecordedCommands()).toContainEqual(
      expect.objectContaining({ type: 'update_firmware', node_id: '400J5-F2C008' })
    );
  });

  it('should apply quickshot', async () => {
    const { consoleSpy } = await suite.runCli(['quickshot', 'set', 'qs-999']);

    expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('Quickshot qs-999 applied'));
    expect(suite.server.getRecordedCommands()).toContainEqual(
      expect.objectContaining({ type: 'set_quickshot', args: { quickshot_id: 'qs-999' } })
    );
  });

  it('should recall preset', async () => {
    const { consoleSpy } = await suite.runCli(['preset', 'recall', '400J5-F2C008', 'p1']);

    expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('Preset p1 recalled'));
    expect(suite.server.getRecordedCommands()).toContainEqual(
      expect.objectContaining({ type: 'recall_preset', node_id: '400J5-F2C008', args: { id: 'p1' } })
    );
  });
});
