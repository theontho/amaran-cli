import type { Command } from 'commander';

export type CompletionShell = 'bash' | 'zsh' | 'fish';

interface CommandSummary {
  name: string;
  description: string;
  options: string[];
  subcommands: CommandSummary[];
}

function summarize(cmd: Command): CommandSummary {
  const options = cmd.options
    .flatMap((opt) => [opt.short, opt.long].filter((flag): flag is string => Boolean(flag)))
    .filter((flag, index, list) => list.indexOf(flag) === index);
  const subcommands = cmd.commands.map(summarize);
  return {
    name: cmd.name(),
    description: cmd.description(),
    options,
    subcommands,
  };
}

function escapeZsh(value: string): string {
  return value.replaceAll('\\', '\\\\').replaceAll("'", "'\\''").replaceAll(':', '\\:');
}

function escapeFish(value: string): string {
  return value.replaceAll('\\', '\\\\').replaceAll("'", "\\'");
}

export function generateCompletionScript(program: Command, shell: string): string {
  const normalized = shell.trim().toLowerCase() as CompletionShell;
  const root = summarize(program);
  const topNames = root.subcommands.map((c) => c.name);
  const globalOpts = root.options;

  if (normalized === 'bash') {
    const cases = root.subcommands
      .map((sub) => {
        const words = [...sub.subcommands.map((c) => c.name), ...sub.options].join(' ');
        return `    ${sub.name})\n      COMPREPLY=( $(compgen -W "${words}" -- "$cur") )\n      return 0\n      ;;`;
      })
      .join('\n');
    return [
      '# bash completion for amaran-cli',
      '_amaran_cli_completions() {',
      '  local cur prev cmd',
      // biome-ignore lint/suspicious/noTemplateCurlyInString: literal bash parameter expansion
      '  cur="${COMP_WORDS[COMP_CWORD]}"',
      // biome-ignore lint/suspicious/noTemplateCurlyInString: literal bash parameter expansion
      '  cmd="${COMP_WORDS[1]}"',
      // biome-ignore lint/suspicious/noTemplateCurlyInString: literal bash parameter expansion
      '  if [[ ${COMP_CWORD} -eq 1 ]]; then',
      `    COMPREPLY=( $(compgen -W "${[...topNames, ...globalOpts].join(' ')}" -- "$cur") )`,
      '    return 0',
      '  fi',
      '  case "$cmd" in',
      cases,
      '  esac',
      '}',
      'complete -F _amaran_cli_completions amaran-cli',
      '',
    ].join('\n');
  }

  if (normalized === 'zsh') {
    const topSpecs = root.subcommands.map((c) => `    '${c.name}:${escapeZsh(c.description)}'`).join('\n');
    const subCases = root.subcommands
      .filter((c) => c.subcommands.length > 0 || c.options.length > 0)
      .map((c) => {
        const items = [
          ...c.subcommands.map((s) => `'${s.name}:${escapeZsh(s.description)}'`),
          ...c.options.map((o) => `'${o}'`),
        ];
        return `    ${c.name})\n      _values 'options' ${items.join(' ')}\n      ;;`;
      })
      .join('\n');
    return [
      '#compdef amaran-cli',
      '_amaran_cli() {',
      '  local -a commands',
      '  commands=(',
      topSpecs,
      '  )',
      '  if (( CURRENT == 2 )); then',
      "    _describe 'command' commands",
      '    return',
      '  fi',
      // biome-ignore lint/suspicious/noTemplateCurlyInString: literal zsh array subscript
      '  case "${words[2]}" in',
      subCases,
      '  esac',
      '}',
      'compdef _amaran_cli amaran-cli',
      '',
    ].join('\n');
  }

  if (normalized === 'fish') {
    const lines = ['# fish completion for amaran-cli'];
    for (const sub of root.subcommands) {
      lines.push(
        `complete -c amaran-cli -n '__fish_use_subcommand' -a '${sub.name}' -d '${escapeFish(sub.description)}'`
      );
      for (const nested of sub.subcommands) {
        lines.push(
          `complete -c amaran-cli -n '__fish_seen_subcommand_from ${sub.name}' -a '${nested.name}' -d '${escapeFish(nested.description)}'`
        );
      }
      for (const flag of sub.options) {
        if (flag.startsWith('--')) {
          lines.push(`complete -c amaran-cli -n '__fish_seen_subcommand_from ${sub.name}' -l '${flag.slice(2)}'`);
        }
      }
    }
    return `${lines.join('\n')}\n`;
  }

  throw new Error(`Unsupported shell "${shell}". Use one of: bash, zsh, fish`);
}

export function registerCompletions(program: Command) {
  program
    .command('completions <shell>')
    .description('Generate shell completion scripts (bash, zsh, fish)')
    .action((shell: string) => {
      process.stdout.write(generateCompletionScript(program, shell));
    });
}

export default registerCompletions;
