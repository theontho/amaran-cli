import chalk from 'chalk';
import type { Command } from 'commander';
import { CURVE_HELP_TEXT } from '../../daylightSimulation/constants.js';
import { parsePositiveStrictNumber } from '../../daylightSimulation/parseUtils.js';
import type { MakeScheduleOptions, Schedule } from '../../daylightSimulation/scheduleMaker.js';
import type { CommandDeps } from '../../deviceControl/types.js';

export interface DaylightScheduleOptionConfig {
  shortLocation?: boolean;
  includeDate?: boolean;
  defaultCurve?: string;
}

export function addDaylightScheduleOptions(command: Command, config: DaylightScheduleOptionConfig = {}): Command {
  const { shortLocation = true, includeDate = false, defaultCurve } = config;
  if (shortLocation) {
    command
      .option('-y, --lat <latitude>', 'Manual latitude (-90 to 90)')
      .option('-x, --lon <longitude>', 'Manual longitude (-180 to 180)');
  } else {
    command
      .option('--lat <latitude>', 'Manual latitude (-90 to 90)')
      .option('--lon <longitude>', 'Manual longitude (-180 to 180)');
  }

  if (includeDate) {
    command.option('-d, --date <date>', 'Date to preview (ISO format, e.g., 2025-10-26)');
  }

  if (defaultCurve !== undefined) {
    command.option('-C, --curve <curve>', CURVE_HELP_TEXT, defaultCurve);
  } else {
    command.option('-C, --curve <curve>', CURVE_HELP_TEXT);
  }

  return command
    .option('-L, --max-lux <value>', 'Simulation peak in lux (scales the whole day)')
    .option('--cloud-cover <value>', 'Cloud cover (0-1)')
    .option('--precipitation <type>', 'Precipitation type');
}

export function parseCliNumberOrExit(
  value: string,
  label: string,
  parser: (input: string, name: string) => number
): number {
  try {
    return parser(value, label);
  } catch (error) {
    console.error(chalk.red(error instanceof Error ? error.message : String(error)));
    process.exit(1);
  }
}

export async function buildScheduleOrExit(
  deps: CommandDeps,
  options: Omit<MakeScheduleOptions, 'maxLuxLimit'> & { maxLux?: string }
): Promise<Schedule> {
  const { maxLux, ...rest } = options;
  const maxLuxLimit =
    maxLux !== undefined ? parseCliNumberOrExit(maxLux, 'max-lux', parsePositiveStrictNumber) : undefined;
  const { ScheduleMaker } = await import('../../daylightSimulation/scheduleMaker.js');
  const maker = new ScheduleMaker(deps);
  try {
    return await maker.makeSchedule({ ...rest, maxLuxLimit });
  } catch (error) {
    console.error(chalk.red(error instanceof Error ? error.message : String(error)));
    process.exit(1);
  }
}
