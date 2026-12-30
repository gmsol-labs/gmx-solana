import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import sdk from "../../pkg-node/gmsol_sdk.js";

const fixture = JSON.parse(readFileSync(
  new URL("../../../cli/tests/fixtures/legacy_reserved_bytes.json", import.meta.url),
  "utf8",
));

test("accepts a full legacy position account and rejects truncation", () => {
  const account = Buffer.from(fixture.position, "base64");
  sdk.Position.decode(account).free();
  assert.throws(() => sdk.Position.decode(account.subarray(0, -1)));
});

test("accepts a full legacy trade event and rejects truncation", () => {
  sdk.TradeEvent.decode_from_base64(fixture.trade_event).free();
  const event = Buffer.from(fixture.trade_event, "base64");
  assert.throws(() =>
    sdk.TradeEvent.decode_from_base64(event.subarray(0, -1).toString("base64")),
  );
});
