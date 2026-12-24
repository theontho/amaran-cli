import { Command } from 'commander';
import { describe, expect, it } from 'vitest';
import {
  type BridgeLight,
  buildDiscoveryConfig,
  buildStatePayload,
  decodeMqttPackets,
  encodeConnectPacket,
  encodePublishPacket,
  encodeSubscribePacket,
  parseBrokerEndpoint,
  parsePublishBody,
  planDaemonCommand,
} from '../ble/mqtt.js';
import { generateCompletionScript, registerCompletions } from '../commands/completions.js';

const ray: BridgeLight = {
  key: 'ray',
  name: 'Ray 120c',
  model: 'ray-120c',
  cctMin: 2300,
  cctMax: 10000,
  hsiSupport: true,
};

const desk: BridgeLight = {
  key: 'desk',
  name: '200x desk',
  model: '200x-s',
  cctMin: 2700,
  cctMax: 6500,
  hsiSupport: false,
};

describe('MQTT bridge helpers and packet codec', () => {
  it('parses broker endpoints with scheme defaults', () => {
    expect(parseBrokerEndpoint('192.168.1.5')).toEqual({ host: '192.168.1.5', port: 1883, useTls: false });
    expect(parseBrokerEndpoint('mqtts://broker.local:8884')).toEqual({
      host: 'broker.local',
      port: 8884,
      useTls: true,
    });
    expect(() => parseBrokerEndpoint('')).toThrow('broker address is required');
  });

  it('builds Home Assistant discovery configs and state payloads', () => {
    const disc = buildDiscoveryConfig(ray, 'amaran', 'homeassistant');
    expect(disc.topic).toBe('homeassistant/light/amaran_ray/config');
    expect(disc.payload).toMatchObject({
      unique_id: 'amaran_ray',
      supported_color_modes: ['color_temp', 'hs'],
      min_kelvin: 2300,
      max_kelvin: 10000,
    });

    const biDisc = buildDiscoveryConfig(desk);
    expect(biDisc.payload.supported_color_modes).toEqual(['color_temp']);

    expect(buildStatePayload({ sleep: false, intensity: 550, mode: 'cct', cct: 4300 })).toEqual({
      state: 'ON',
      brightness: 55,
      color_mode: 'color_temp',
      color_temp_kelvin: 4300,
    });
    expect(buildStatePayload({ sleep: false, intensity: 200, mode: 'hsi', hue: 120, sat: 80 })).toEqual({
      state: 'ON',
      brightness: 20,
      color_mode: 'hs',
      color: { h: 120, s: 80 },
    });
  });

  it('plans daemon actions from Home Assistant JSON payloads', () => {
    expect(planDaemonCommand({ state: 'OFF' }, desk)).toEqual({ action: 'off', body: {} });
    expect(planDaemonCommand({ state: 'ON', color_temp_kelvin: 5600, brightness: 40 }, desk)).toEqual({
      action: 'cct',
      body: { kelvin: 5600, brightness: 40 },
    });
    expect(planDaemonCommand({ color_temp: 250 }, desk)).toEqual({
      action: 'cct',
      body: { kelvin: 4000 },
    });
    expect(planDaemonCommand({ color: { h: 240, s: 100 }, brightness: 25 }, ray)).toEqual({
      action: 'hsi',
      body: { hue: 240, saturation: 100, brightness: 25 },
    });
    expect(() => planDaemonCommand({ color: { h: 240, s: 100 } }, desk)).toThrow('does not support HSI');
  });

  it('encodes and decodes MQTT 3.1.1 packets cleanly', () => {
    const conn = encodeConnectPacket({ clientId: 'amaran-test', willTopic: 'amaran/status', willMessage: 'offline' });
    const pub = encodePublishPacket('amaran/desk/set', '{"state":"ON"}', true);
    const sub = encodeSubscribePacket(1, 'amaran/desk/set');
    const { packets, rest } = decodeMqttPackets(Buffer.concat([conn, pub, sub]));
    expect(rest.length).toBe(0);
    expect(packets.map((p) => p.type)).toEqual([1, 3, 8]);
    expect(parsePublishBody(packets[1].flags, packets[1].body)).toEqual({
      topic: 'amaran/desk/set',
      payload: '{"state":"ON"}',
    });
  });
});

describe('shell completions', () => {
  it('generates bash, zsh, and fish completion scripts from Commander metadata', () => {
    const program = new Command('amaran-cli');
    program.command('list').description('List lights').option('--json', 'JSON output');
    registerCompletions(program);

    const bash = generateCompletionScript(program, 'bash');
    expect(bash).toContain('complete -F _amaran_cli_completions amaran-cli');
    expect(bash).toContain('list');

    const zsh = generateCompletionScript(program, 'zsh');
    expect(zsh).toContain('#compdef amaran-cli');
    expect(zsh).toContain("'list:List lights'");

    const fish = generateCompletionScript(program, 'fish');
    expect(fish).toContain("complete -c amaran-cli -n '__fish_use_subcommand' -a 'list'");

    expect(() => generateCompletionScript(program, 'tcsh')).toThrow('Unsupported shell');
  });
});
