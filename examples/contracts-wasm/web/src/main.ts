import { initWeb, renderReceipt } from "./app.js";

async function boot(): Promise<void> {
  await initWeb();
  const el = document.getElementById("output");
  if (el) {
    el.textContent = renderReceipt({
      sku: "WIDGET-A",
      unitCents: 2500,
      quantity: 4,
      discountBps: 500,
      taxBps: 800,
    });
  }
}

void boot();
