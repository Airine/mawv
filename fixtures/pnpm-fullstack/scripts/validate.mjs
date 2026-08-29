import { readFile } from "node:fs/promises";

const step = process.argv[2];
const frontend = JSON.parse(await readFile("apps/frontend/app.json", "utf8"));
const backend = JSON.parse(await readFile("apps/backend/api.json", "utf8"));
const contract = JSON.parse(await readFile("packages/contracts/user.json", "utf8"));

if (!step) throw new Error("validation step is required");
if (step === "contract" && (frontend.consumes !== contract.name || backend.provides !== contract.name)) {
  throw new Error("frontend/backend contract mismatch");
}
if (step === "smoke" && !frontend.consumes) throw new Error("frontend is unhealthy");
console.log(`${step}: ok`);
