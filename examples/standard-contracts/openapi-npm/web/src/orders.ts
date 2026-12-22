import type { components, paths } from "./generated/orders-api";

type Order = components["schemas"]["Order"];
export type GetOrderResponse =
  paths["/orders/{order_id}"]["get"]["responses"]["200"]["content"]["application/json"];

export function formatTotal(order: Order): string {
  const items = order.items.reduce((n, item) => n + item.quantity, 0);
  return `${order.id}: $${(order.total_cents / 100).toFixed(2)} for ${items} item(s)`;
}

export const draft: components["schemas"]["NewOrder"] = {
  customer_id: "c1",
  items: [{ sku: "tea", quantity: 2, unit_price_cents: 450 }],
};
