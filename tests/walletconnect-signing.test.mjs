import assert from 'node:assert/strict'
import test from 'node:test'
import { request_payload } from '../src/routes/ethereum/walletconnect/protocol.ts'

const large = 12_345_678_901_234_567_890n
function serialize(value, type = 'uint256') {
  const data = { types: { Order: [{ name: 'values', type: type + '[]' }] }, primaryType: 'Order',
    domain: { chainId: 1n }, message: { values: [value] } }
  const request = { chain: 1, peer: { verified: false }, event: { topic: 'topic', id: 1,
    params: { request: { method: 'eth_signTypedData_v4', params: ['0x1', data] } } } }
  const deadline = Math.floor(Date.now() / 1000) + 60
  return JSON.parse(request_payload(request, deadline, deadline, 'handle').params_json)[1]
}

test('typed payload preserves exact large integer and domain values', () => {
  const data = serialize(large)
  assert.deepEqual(data.message.values, [large.toString()])
  assert.equal(data.domain.chainId, '1')
})

test('typed payload rejects ambiguous conversions', () => {
  assert.throws(() => serialize(large, 'string'))
  assert.throws(() => serialize(Number.MAX_SAFE_INTEGER + 1))
  assert.deepEqual(serialize('plain', 'string').message.values, ['plain'])
})
