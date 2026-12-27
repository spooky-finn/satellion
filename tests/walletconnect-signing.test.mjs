import assert from 'node:assert/strict'
import { test } from 'node:test'
import { request_payload } from '../src/routes/ethereum/walletconnect/request-payload.ts'

const large = 12_345_678_901_234_567_890n

function serialize(value, type = 'uint256') {
  const data = {
    types: { Order: [{ name: 'values', type: `${type}[]` }] },
    primaryType: 'Order',
    domain: { chainId: 1n },
    message: { values: [value] },
  }
  const request = { method: 'eth_signTypedData_v4', params: ['0x1', data] }
  const deadline = Math.floor(Date.now() / 1000) + 60
  const payload = request_payload(
    {
      chain: 1,
      peer: { verified: false },
      event: { topic: 'topic', id: 1, params: { request } },
    },
    deadline,
    deadline,
    'handle',
  )
  return JSON.parse(payload.params_json)[1]
}

test('typed payload follows fixed and dynamic dimensions without coercing other fields', () => {
  const values = [[large, 2n], [3n, 4n]]
  const data = serialize(values, 'uint256[2][]')
  assert.deepEqual(data.message.values, [[[large.toString(), '2'], ['3', '4']]])
  assert.throws(() => serialize(values, 'bytes32[2][]'), /Unexpected bigint/)
})

test('typed payload preserves exact large integer and domain values', () => {
  const data = serialize(large)
  assert.deepEqual(data.message.values, [large.toString()])
  assert.equal(data.domain.chainId, '1')
})

test('typed payload rejects ambiguous conversions', () => {
  assert.throws(() => serialize(large, 'string'), /Unexpected bigint/)
  assert.throws(
    () => serialize(Number.MAX_SAFE_INTEGER + 1),
    /represented exactly/,
  )
  assert.deepEqual(serialize('plain', 'string').message.values, ['plain'])
})
