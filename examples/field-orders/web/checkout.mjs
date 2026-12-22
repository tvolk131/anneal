import { decodeOrder } from "./client/orders.mjs"

// Consumer code: total an order received over the wire.
export function totalCents(payload) {
  const order = decodeOrder(payload)
  return order.items.reduce((sum, item) => sum + item.quantity * item.unit_cents, 0)
}

export function canShip(payload) {
  return decodeOrder(payload).status === "paid"
}
