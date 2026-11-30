// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

// TransferToken.json contains the ABI and creation bytecode for this fixture.
// Compile with solc 0.8.28, optimizer enabled (200 runs), and no metadata hash.
contract TransferToken {
    mapping(address => uint256) public balanceOf;

    constructor(address holder, uint256 initialBalance) {
        balanceOf[holder] = initialBalance;
    }

    function transfer(address recipient, uint256 amount) external returns (bool) {
        balanceOf[msg.sender] -= amount;
        balanceOf[recipient] += amount;
        return true;
    }
}
