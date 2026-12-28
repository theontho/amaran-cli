import { writeFile } from 'node:fs/promises';
import chalk from 'chalk';
import type { Command } from 'commander';
import { DEFAULT_CURVE } from '../../daylightSimulation/constants.js';
import { parsePositiveStrictNumber } from '../../daylightSimulation/parseUtils.js';
import type { CommandDeps, CommandOptions } from '../../deviceControl/types.js';
import { addDaylightScheduleOptions, buildScheduleOrExit, parseCliNumberOrExit } from './scheduleHelpers.js';

type ScheduleCommandOptions = {
  lat?: string;
  lon?: string;
  date?: string;
  interval?: string;
  curve?: string;
  maxLux?: string;
  cloudCover?: string;
  precipitation?: string;
  privacyOff: boolean;
};

export function registerPrintSchedule(program: Command, deps: CommandDeps) {
  const { asyncCommand } = deps;

  const command = program.command('print').description('Preview auto-cct schedule from sunrise to sunset');
  addDaylightScheduleOptions(command, { includeDate: true, defaultCurve: DEFAULT_CURVE })
    .option('-i, --interval <minutes>', 'Minutes between schedule entries (default: 30)', '30')
    .option('-c, --csv', 'Output as CSV format')
    .option('-o, --output <file>', 'Output result to a file')
    .option('--privacy-off', 'Show full IP address and precise coordinates', false)
    .action(asyncCommand(handlePrintSchedule(deps)));
}

function handlePrintSchedule(deps: CommandDeps) {
  return async (options: CommandOptions & ScheduleCommandOptions & { csv?: boolean; output?: string }) => {
    const intervalMinutes = parseCliNumberOrExit(options.interval ?? '30', 'Interval', parsePositiveStrictNumber);

    const [schedule, { textSchedule }] = await Promise.all([
      buildScheduleOrExit(deps, {
        lat: options.lat,
        lon: options.lon,
        date: options.date,
        intervalMinutes,
        curves: options.curve,
        includeSpecialTimes: true,
        cloudCover: options.cloudCover,
        precipitation: options.precipitation,
        maxLux: options.maxLux,
      }),
      import('../../daylightSimulation/textSchedule.js'),
    ]);

    const output = textSchedule(schedule, {
      csv: options.csv,
      privacyOff: options.privacyOff,
      interval: String(intervalMinutes),
      stripAnsi: Boolean(options.output),
    });

    if (options.output) {
      try {
        await writeFile(options.output, output);
        console.log(chalk.green(`Schedule saved to ${options.output}`));
      } catch (error) {
        console.error(chalk.red(`Failed to write to file: ${(error as Error).message}`));
        process.exit(1);
      }
    } else {
      console.log(output);
    }
  };
}

export default registerPrintSchedule;
