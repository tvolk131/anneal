import type { Event } from "../bindings/tasks";

export function toast(event: Event): string {
  switch (event.kind) {
    case "taskAdded":
      return `Added ${event.task.title}`;
    case "taskUpdated":
      return `${event.task.done ? "Done" : "Updated"}: ${event.task.title}`;
    case "rejected":
      return `Rejected: ${event.reason}`;
  }
}
