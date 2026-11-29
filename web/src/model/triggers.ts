import type { MemorySource, Trigger, TriggerField } from '../api/types';

/** The eight strings a trigger can name, in the order the documentation lists them. */
export const triggerFields: TriggerField[] = [
  'user_message',
  'assistant_message',
  'agent_message',
  'tool_name',
  'tool_input',
  'tool_result',
  'shell_directory',
  'session_directory',
];

/**
 * What a field select offers. `any` comes first and is the default, because a
 * trigger that names no field matches every text, which is the plain case; the eight
 * texts narrow it.
 */
export const triggerFieldChoices: TriggerField[] = ['any', ...triggerFields];

/**
 * The concrete fields selected by a trigger, in order and without duplicates.
 * An empty list represents `any` (every text the hook sees).
 */
export function selectedFields(trigger: Trigger): TriggerField[] {
  if (trigger.on === undefined || trigger.on === 'any') return [];
  const raw = Array.isArray(trigger.on) ? trigger.on : [trigger.on];
  const seen = new Set<TriggerField>();
  const result: TriggerField[] = [];
  for (const field of raw) {
    if (field === 'any' || seen.has(field)) continue;
    seen.add(field);
    result.push(field);
  }
  return result;
}

/**
 * The trigger with its fields changed. Zero fields leaves `on` out (`any`),
 * one field writes a scalar `on: field`, and two or more write `on: [...]`.
 * The machine is a condition of its own and survives the change of fields.
 */
export function withFields(trigger: Trigger, fields: TriggerField[]): Trigger {
  const { machine, pattern } = trigger;
  const kept = machine !== undefined && machine !== '' ? { machine } : {};
  const unique: TriggerField[] = [];
  const seen = new Set<TriggerField>();
  for (const field of fields) {
    if (field === 'any' || seen.has(field)) continue;
    seen.add(field);
    unique.push(field);
  }
  if (unique.length === 0) return { pattern, ...kept };
  if (unique.length === 1) return { on: unique[0], pattern, ...kept };
  return { on: unique, pattern, ...kept };
}

/** Human-readable selector summary for conflict diffs and display. */
export function formatTriggerOn(trigger: Trigger): string {
  const fields = selectedFields(trigger);
  return fields.length === 0 ? 'any' : fields.join(', ');
}

/** The trigger with its machine changed; an empty name is no machine at all. */
export function withMachine(trigger: Trigger, machine: string): Trigger {
  const { on, pattern } = trigger;
  const named = machine.trim();
  return { ...(on === undefined ? {} : { on }), pattern, ...(named === '' ? {} : { machine: named }) };
}

/**
 * The sources a memory is usually written by, offered as suggestions. A source is
 * free text, so a memory may carry a word that is not on this list.
 */
export const memorySources: MemorySource[] = ['user', 'assistant'];

/** A comma-separated list of ids, as the id fields take them. */
export function parseIdList(text: string): string[] {
  return text
    .split(',')
    .map((part) => part.trim())
    .filter((part) => part !== '');
}
