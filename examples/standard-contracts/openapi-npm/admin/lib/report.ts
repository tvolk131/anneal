import type { components, operations } from "./api";

type Order = components["schemas"]["Order"];
export type ListOrdersQuery = NonNullable<operations["list_orders"]["parameters"]["query"]>;

export function countByStatus(orders: Order[]): Record<Order["status"], number> {
  const counts: Record<Order["status"], number> = { open: 0, paid: 0, shipped: 0 };
  for (const order of orders) counts[order.status] += 1;
  return counts;
}

export const query: ListOrdersQuery = { customer_id: "c1" };
