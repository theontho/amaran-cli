import * as fs from 'node:fs';
import * as path from 'node:path';
import chalk from 'chalk';
import type { Command } from 'commander';
import type { GraphScheduleOptions } from '../../daylightSimulation/graphSchedule.js';
import { parseStrictInteger } from '../../daylightSimulation/parseUtils.js';
import type { CommandDeps, CommandOptions } from '../../deviceControl/types.js';
import { addDaylightScheduleOptions, buildScheduleOrExit, parseCliNumberOrExit } from './scheduleHelpers.js';

const VALID_METRICS = ['cct', 'intensity', 'lux', 'both', 'all'] as const;
type GraphMetrics = NonNullable<GraphScheduleOptions['metrics']>;

type GraphCommandOptions = {
  lat?: string;
  lon?: string;
  date?: string;
  curve?: string;
  width?: string;
  height?: string;
  output?: string;
  metrics?: string;
  maxLux?: string;
  cloudCover?: string;
  precipitation?: string;
};

function parsePositiveInteger(value: string, label: string): number {
  const parsed = parseStrictInteger(value, label);
  if (parsed <= 0) {
    throw new Error(`${label} must be a positive integer`);
  }
  return parsed;
}

function parseMetrics(value: string | undefined): GraphMetrics {
  const metric = value ?? 'both';
  if ((VALID_METRICS as readonly string[]).includes(metric)) {
    return metric as GraphMetrics;
  }
  console.error(chalk.red(`metrics must be one of: ${VALID_METRICS.join(', ')}`));
  process.exit(1);
}

export function registerGraphSchedule(program: Command, deps: CommandDeps) {
  const { asyncCommand } = deps;

  const command = program.command('graph').description('Generate a graph of the auto-cct schedule');
  addDaylightScheduleOptions(command, { includeDate: true })
    .option('-o, --output <filename>', 'Output filename (default: schedule-<date>.png)')
    .option('-W, --width <width>', 'Image width in pixels (default: 1200)', '1200')
    .option('-H, --height <height>', 'Image height in pixels (default: 600)', '600')
    .option('-m, --metrics <type>', 'Metrics to graph: cct, intensity, lux, both, or all (default: both)', 'both')
    .action(asyncCommand(handleGraphSchedule(deps)));
}

function handleGraphSchedule(deps: CommandDeps) {
  return async (options: CommandOptions & GraphCommandOptions) => {
    const width =
      options.width !== undefined ? parseCliNumberOrExit(options.width, 'width', parsePositiveInteger) : undefined;
    const height =
      options.height !== undefined ? parseCliNumberOrExit(options.height, 'height', parsePositiveInteger) : undefined;
    const metrics = parseMetrics(options.metrics);

    const [schedule, { graphSchedule }] = await Promise.all([
      buildScheduleOrExit(deps, {
        lat: options.lat,
        lon: options.lon,
        date: options.date,
        intervalMinutes: 1,
        curves: options.curve,
        includeSpecialTimes: false,
        bufferMinutes: 30,
        cloudCover: options.cloudCover,
        precipitation: options.precipitation,
        maxLux: options.maxLux,
      }),
      import('../../daylightSimulation/graphSchedule.js'),
    ]);

    try {
      const buffer = await graphSchedule(schedule, {
        width,
        height,
        metrics,
      });

      let filename = options.output;
      if (!filename) {
        const dateStr = schedule.date.toISOString().split('T')[0];
        filename = `schedule-${dateStr}.png`;
      }
      if (!filename.toLowerCase().endsWith('.png')) filename += '.png';
      const outputPath = path.resolve(process.cwd(), filename);
      fs.writeFileSync(outputPath, buffer);
      console.log(chalk.green(`Graph saved to ${outputPath}`));
    } catch (error) {
      console.error(chalk.red('Error generating graph:'), error);
      process.exit(1);
    }
  };
}

export default registerGraphSchedule;
