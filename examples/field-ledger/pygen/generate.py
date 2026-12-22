"""Generate a typed Python decoder package from the Node ledger contract."""
import json
from pathlib import Path

PY = {"string": "str", "integer": "int", "enum": "str"}


def render(contract):
    out = ['"""Generated from contract.json. Do not edit."""', "from dataclasses import dataclass",
           "from typing import Optional", "", "", "class ContractError(ValueError):", "    pass", ""]
    for name, spec in sorted(contract.items()):
        required = [(k, v) for k, v in spec.items() if v["required"]]
        optional = [(k, v) for k, v in spec.items() if not v["required"]]
        out += ["", "@dataclass(frozen=True)", f"class {name}:"]
        out += [f"    {k}: {PY[v['type']]}" for k, v in required]
        out += [f"    {k}: Optional[{PY[v['type']]}] = None" for k, v in optional]
        out += ["", f"SPEC_{name.upper()} = {dict(sorted(spec.items()))!r}", "", "",
                f"def decode_{name.lower()}(data):",
                f"    spec = SPEC_{name.upper()}",
                "    unknown = sorted(set(data) - set(spec))",
                "    if unknown:",
                "        raise ContractError(f'{unknown[0]}: unknown field')",
                "    for key, rule in spec.items():",
                "        if key not in data:",
                "            if rule['required']:",
                "                raise ContractError(f'{key}: missing')",
                "            continue",
                "        value = data[key]",
                "        kind = {'string': str, 'integer': int, 'enum': str}[rule['type']]",
                "        if type(value) is not kind:",
                "            raise ContractError(f\"{key}: expected {rule['type']}\")",
                "        if rule['type'] == 'enum' and value not in rule['values']:",
                "            raise ContractError(f'{key}: {value!r} not allowed')",
                f"    return {name}(**data)", ""]
    return "\n".join(out)


if __name__ == "__main__":
    contract = json.loads(Path("contract.json").read_text())
    Path("ledger_client").mkdir(exist_ok=True)
    Path("ledger_client/__init__.py").write_text(render(contract))
