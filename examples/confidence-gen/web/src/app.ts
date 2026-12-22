import {
  API_TITLE,
  API_VERSION,
  createClient,
  type Fetch,
  type Order,
} from "../generated/client/index.ts"

export function summary(orders: Order[]): string {
  const units = orders.reduce((total, order) => total + order.quantity, 0)
  return `${orders.length} order(s), ${units} unit(s)`
}

export async function reorder(fetchImpl: Fetch, id: number): Promise<Order> {
  const api = createClient("https://orders.invalid", fetchImpl)
  const previous = await api.getOrder(id)
  return api.createOrder({ sku: previous.sku, quantity: previous.quantity })
}

export function page(orders: Order[]): string {
  const rows = orders
    .map((order) => `<li>#${order.id} ${order.sku} × ${order.quantity}</li>`)
    .join("")
  return `<!doctype html>\n<title>${API_TITLE}</title>\n<h1>${API_TITLE} v${API_VERSION}</h1>\n<p>${summary(orders)}</p>\n<ul>${rows}</ul>\n`
}
