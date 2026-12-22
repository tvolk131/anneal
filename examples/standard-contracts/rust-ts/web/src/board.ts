import type { Command, Priority, Task } from "./generated/tasks";

export function describe(task: Task): string {
  const due = task.dueDate ? ` (due ${task.dueDate})` : "";
  return `${task.done ? "✓" : "•"} ${task.title}${due} [${task.priority}]`;
}

export function label(command: Command): string {
  switch (command.kind) {
    case "addTask":
      return `Add “${command.title}” (${command.priority})`;
    case "complete":
      return `Complete #${command.id}`;
    case "rename":
      return `Rename #${command.id} to “${command.title}”`;
  }
}

export const defaultPriority: Priority = "normal";
