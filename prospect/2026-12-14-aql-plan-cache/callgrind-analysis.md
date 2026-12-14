| class | C Ir/stmt | P | PP | MCP (inline) | C run spread | save P | save PP | MCP save (K upper bound) |
|---|---|---|---|---|---|---|---|---|
| cur_point | 35,139 | 24,194 | 16,598 | 102,429 | 0.5% | 31.1% | 52.8% | 18.1% |
| cur_1hop | 77,354 | 61,243 | 50,604 | 181,179 | 3.9% | 20.8% | 34.6% | 14.8% |
| asof_1hop | 87,372 | 67,291 | 57,332 | 189,371 | 2.4% | 23.0% | 34.4% | 15.9% |
| asof_hub_in | 837,100 | 812,037 | 806,263 | 1,623,401 | 0.1% | 3.0% | 3.7% | 1.9% |
| asof_2hop | 186,869 | 163,150 | 148,634 | 376,528 | 0.3% | 12.7% | 20.5% | 10.2% |
| label_where_limit | 624,856 | 614,216 | 571,831 | 752,055 | 1.4% | 1.7% | 8.5% | 7.1% |

M = 27.4% (line 20%), K = 12.5% (line 10%), median save P = 16.8% (0.8*M = 21.9%), controls over 2% spread: 2
verdict: UNDETERMINED
worst cases: max save PP 52.8% (cur_point), min 3.7% (asof_hub_in)
