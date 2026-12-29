import assert from "node:assert/strict";
import { test } from "node:test";
import sdk from "../../pkg-node/gmsol_sdk.js";

test("decodes a legacy position account with its original allocation", () => {
  const account = Buffer.alloc(8 + 672);
  account.set([170, 188, 143, 228, 122, 64, 247, 208]);
  account.fill(21, 8 + 2, 8 + 34);
  account.writeBigUInt64LE(47n, 8 + 144);

  sdk.Position.decode(account).free();
  assert.throws(() => sdk.Position.decode(account.subarray(0, -1)));
});

test("decodes a legacy trade event with both position snapshots", () => {
  const event = Buffer.alloc(8 + 1232);
  event.set([189, 219, 127, 211, 78, 230, 97, 238]);
  event.writeBigUInt64LE(47n, 8 + 256);
  event.writeBigUInt64LE(48n, 8 + 528);

  sdk.TradeEvent.decode_from_base64(event.toString("base64")).free();
  assert.throws(() =>
    sdk.TradeEvent.decode_from_base64(event.subarray(0, -1).toString("base64")),
  );
});
