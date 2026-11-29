import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { bytesToHex, hashTypedData, hexToBytes, numberToBytes } from "viem";
import { generatePrivateKey, privateKeyToAccount } from "viem/accounts";
import sdk from "../../pkg-node/gmsol_sdk.js";

const {
  build_evm_proxy_cancel_transaction,
  build_evm_proxy_cancel_typed_data,
  build_evm_proxy_set_referral_code_transaction,
  build_evm_proxy_set_referral_code_typed_data,
  build_evm_proxy_withdraw_transaction,
  build_evm_proxy_withdraw_typed_data,
} = sdk;

const EVM_RECOVERY_ID_OFFSET = 27;
const u64 = (value) => numberToBytes(value, { size: 8 }).reverse();
const SYSTEM_PROGRAM = "11111111111111111111111111111111";

const vector = JSON.parse(
  readFileSync(new URL("../../../evm-proxy-intent/fixtures/cancel.json", import.meta.url)),
);
const cancel = {
  program: { id: vector.program },
  evm_address: vector.evmAddress,
  chain_id: BigInt(vector.chainId),
  nonce: BigInt(vector.nonce),
  deadline: BigInt(vector.deadline),
};
const typedData = () =>
  build_evm_proxy_cancel_typed_data({
    ...cancel,
    store: vector.store,
    genesis_hash: vector.genesisHash,
  });

test("Cancel typed data hashes to the digest the program verifies", () => {
  assert.equal(hashTypedData(typedData()), vector.digest);
});

test("Cancel transaction carries the signed fields and a viem signature", async () => {
  const signature = hexToBytes(
    await privateKeyToAccount(generatePrivateKey()).signTypedData(typedData()),
  );
  const group = build_evm_proxy_cancel_transaction({
    ...cancel,
    signature: bytesToHex(signature),
    payer: SYSTEM_PROGRAM,
    recent_blockhash: SYSTEM_PROGRAM,
  });
  const [[transaction]] = group.serialize();
  group.free();
  const args = Buffer.concat([
    numberToBytes(cancel.chain_id, { size: 32 }),
    u64(cancel.nonce),
    u64(cancel.deadline),
    signature.subarray(0, 64),
    Uint8Array.of(signature[64] - EVM_RECOVERY_ID_OFFSET),
  ]);
  assert.ok(Buffer.from(transaction).includes(args));
});

const withdrawVector = JSON.parse(
  readFileSync(new URL("../../../evm-proxy-intent/fixtures/withdraw.json", import.meta.url)),
);
const withdraw = {
  program: { id: withdrawVector.program },
  evm_address: withdrawVector.evmAddress,
  chain_id: BigInt(withdrawVector.chainId),
  mint: withdrawVector.mint,
  amount: BigInt(withdrawVector.amount),
  decimals: withdrawVector.decimals,
  recipient: withdrawVector.recipient,
  nonce: BigInt(withdrawVector.nonce),
  deadline: BigInt(withdrawVector.deadline),
};
const withdrawTypedData = () =>
  build_evm_proxy_withdraw_typed_data({
    ...withdraw,
    store: withdrawVector.store,
    genesis_hash: withdrawVector.genesisHash,
  });

test("Withdraw typed data hashes to the digest the program verifies", () => {
  assert.equal(hashTypedData(withdrawTypedData()), withdrawVector.digest);
});

test("Withdraw transaction carries the signed fields and a viem signature", async () => {
  const signature = hexToBytes(
    await privateKeyToAccount(generatePrivateKey()).signTypedData(withdrawTypedData()),
  );
  const group = build_evm_proxy_withdraw_transaction({
    ...withdraw,
    signature: bytesToHex(signature),
    payer: SYSTEM_PROGRAM,
    recent_blockhash: SYSTEM_PROGRAM,
  });
  const [[transaction]] = group.serialize();
  group.free();
  const args = Buffer.concat([
    numberToBytes(withdraw.chain_id, { size: 32 }),
    u64(withdraw.amount),
    Uint8Array.of(withdraw.decimals),
    u64(withdraw.nonce),
    u64(withdraw.deadline),
    signature.subarray(0, 64),
    Uint8Array.of(signature[64] - EVM_RECOVERY_ID_OFFSET),
  ]);
  assert.ok(Buffer.from(transaction).includes(args));
});

const referralCodeVector = JSON.parse(
  readFileSync(
    new URL("../../../evm-proxy-intent/fixtures/set_referral_code.json", import.meta.url),
  ),
);
const referralCode = {
  program: { id: referralCodeVector.program },
  evm_address: referralCodeVector.evmAddress,
  chain_id: BigInt(referralCodeVector.chainId),
  code: referralCodeVector.codeString,
  nonce: BigInt(referralCodeVector.nonce),
  deadline: BigInt(referralCodeVector.deadline),
};
const referralCodeTypedData = () =>
  build_evm_proxy_set_referral_code_typed_data({
    ...referralCode,
    store: referralCodeVector.store,
    genesis_hash: referralCodeVector.genesisHash,
  });

test("SetReferralCode typed data hashes to the digest the program verifies", () => {
  assert.equal(hashTypedData(referralCodeTypedData()), referralCodeVector.digest);
});

test("SetReferralCode transaction carries the signed fields and a viem signature", async () => {
  const signature = hexToBytes(
    await privateKeyToAccount(generatePrivateKey()).signTypedData(referralCodeTypedData()),
  );
  const group = build_evm_proxy_set_referral_code_transaction({
    ...referralCode,
    signature: bytesToHex(signature),
    payer: SYSTEM_PROGRAM,
    recent_blockhash: SYSTEM_PROGRAM,
  });
  const [[transaction]] = group.serialize();
  group.free();
  const args = Buffer.concat([
    numberToBytes(referralCode.chain_id, { size: 32 }),
    hexToBytes(referralCodeVector.code),
    u64(referralCode.nonce),
    u64(referralCode.deadline),
    signature.subarray(0, 64),
    Uint8Array.of(signature[64] - EVM_RECOVERY_ID_OFFSET),
  ]);
  assert.ok(Buffer.from(transaction).includes(args));
});
