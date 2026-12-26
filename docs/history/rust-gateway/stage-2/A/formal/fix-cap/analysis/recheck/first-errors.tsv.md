> 来源 `T/A/formal/fix-cap/analysis/recheck/first-errors.tsv`，原件第 1–23 行。历史材料仅供参考。 · [总览](../../../../../../README.md) · [来源清单](../../../../../../SOURCES.md)

# first-errors.tsv

宽表保留原 TSV 列顺序。

```text
batch	run	sessions	surface	at_us	packet	method	interface	status	body	prior_unique_creates	provider_prior_200_heads	same_us_candidates
primary	all-go-hydration	1	gateway	1798239948384453	103	POST	/api/session/subscribe	404	"{""error"":""not_found"",""detail"":""session not found""}"	1	0	"[[""gateway"",103]]"
primary	all-go-hydration	100	gateway	1798239974175123	2235	POST	/api/session/subscribe	404	"{""error"":""not_found"",""detail"":""session not found""}"	100	0	"[[""gateway"",2235]]"
primary	all-go-hydration	500	gateway	1798240000538197	12668	POST	/api/session/subscribe	404	"{""error"":""not_found"",""detail"":""session not found""}"	500	0	"[[""gateway"",12668],[""gateway"",12669]]"
primary	all-r0-hydration	100	gateway	1798239066729830	409	POST	/api/session/create	503	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"	0	0	"[[""gateway"",409]]"
primary	all-r0-hydration	500	gateway	1798239067652756	1187	POST	/api/session/create	503	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"	0	0	"[[""gateway"",1187]]"
primary	all-r0-hydration-long	100	gateway	1798239098312243	529	POST	/api/session/create	503	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"	0	0	"[[""gateway"",529]]"
primary	all-r0-hydration-long	500	gateway	1798239099209259	1306	POST	/api/session/create	503	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"	0	0	"[[""gateway"",1306]]"
primary	all-r0-mixed	50	gateway	1798239030933469	715	POST	/api/session/create	503	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"	0	0	"[[""gateway"",715]]"
primary	all-r0-mixed	100	gateway	1798239031412301	1227	POST	/api/session/create	503	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"	0	0	"[[""gateway"",1227]]"
primary	all-r0-mixed	200	gateway	1798239032317932	2005	POST	/api/session/create	503	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"	0	0	"[[""gateway"",2005]]"
primary	all-r0-mixed	300	gateway	1798239034076331	3282	POST	/api/session/create	503	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"	0	0	"[[""gateway"",3282],[""gateway"",3283]]"
primary	all-r0-mixed	500	gateway	1798239036553709	5047	POST	/api/session/create	503	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"	0	0	"[[""gateway"",5047]]"
primary	all-r0-pure_stream	50	gateway	1798238995021062	5233	POST	/api/session/create	503	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"	0	0	"[[""gateway"",5233]]"
primary	all-r0-pure_stream	100	gateway	1798238995498481	5746	POST	/api/session/create	503	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"	0	0	"[[""gateway"",5746]]"
primary	all-r0-pure_stream	200	gateway	1798238996369203	6520	POST	/api/session/create	503	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"	0	0	"[[""gateway"",6520]]"
primary	all-r0-pure_stream	300	gateway	1798239000390015	9053	POST	/api/session/create	503	"{""error"":""service_unavailable"",""detail"":""agent history live window capacity exhausted""}"	247	0	"[[""gateway"",9053]]"
primary	all-r0-pure_stream	500	gateway	1798239000641847	9556	POST	/api/session/create	503	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"	0	0	"[[""gateway"",9556]]"
primary	all-r1-mixed	500	upstream TCP	1798239402462553	2349916	POST	/v1/chat/completions			500	144	"[[""upstream TCP"",2349916]]"
primary	all-r1-pure_stream	500	upstream TCP	1798239236574387	3143792	POST	/v1/chat/completions			500	167	"[[""upstream TCP"",3143792]]"
interleaved	01-r1-pure_stream	500	upstream TCP	1798240114142686	39019	POST	/v1/chat/completions			500	211	"[[""upstream TCP"",39019],[""upstream TCP"",39020]]"
interleaved	04-r0-pure_stream	500	gateway	1798240226456643	255	POST	/api/session/create	503	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"	0	0	"[[""gateway"",255]]"
interleaved	07-r0-mixed	500	gateway	1798240294060886	255	POST	/api/session/create	503	"{""error"":""service_unavailable"",""detail"":""configuration I/O capacity exhausted""}"	0	0	"[[""gateway"",255]]"
```
