> 来源 `T/A/cap/first-failure.tsv`，原件第 1–8 行。历史材料仅供参考。 · [总览](../../../README.md) · [来源清单](../../../SOURCES.md)

# first-failure.tsv

宽表保留原 TSV 列顺序。

```text
sessions	selected_in_capture_order	wire_line	flow	request	request_header_packet	request_header_epoch_us	request_body_packet	request_body_epoch_us	response_header_packet	response_header_epoch_us	response_complete_packet	response_complete_epoch_us	elapsed_ms	method	path	status	prior_create_200	all_create_ok	frozen_create_failed	body
50	True	166	15	15	5185	1798141332340928	5249	1798141332342190	5305	1798141332410935	5305	1798141332410935	70.007	POST	/api/session/create	503	0	45	5	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"
50	False	168	14	14	5183	1798141332340886	5247	1798141332342171	5306	1798141332410935	5306	1798141332410935	70.049	POST	/api/session/create	503	0	45	5	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"
100	True	480	47	65	5691	1798141332810912	5755	1798141332811724	5817	1798141332876664	5817	1798141332876664	65.752	POST	/api/session/create	503	0	97	3	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"
200	True	994	99	185	6504	1798141333697415	6568	1798141333698078	6596	1798141333766546	6596	1798141333766546	69.131	POST	/api/session/create	503	0	197	3	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"
300	True	1908	123	377	7761	1798141335470774	7825	1798141335471506	7875	1798141335540311	7875	1798141335540311	69.537	POST	/api/session/create	503	0	256	44	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"
300	False	1910	117	371	7749	1798141335470598	7813	1798141335471423	7876	1798141335540311	7876	1798141335540311	69.713	POST	/api/session/create	503	0	256	44	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"
500	True	4188	154	928	10787	1798141339751720	10789	1798141339751853	10876	1798141339915988	10876	1798141339915988	164.268	POST	/api/session/create	503	242	256	244	"{""error"":""service_unavailable"",""detail"":""agent history live window capacity exhausted""}"
```
