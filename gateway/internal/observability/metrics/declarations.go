package metrics

const (
	MetricsSeriesDropped   Metric = "wing_metrics_series_dropped_total"
	MetricsCollectorErrors Metric = "wing_metrics_collector_errors_total"
	BuildInfo              Metric = "wing_build_info"
	GatewayUptime          Metric = "wing_gateway_uptime_seconds"
	SetupMode              Metric = "wing_gateway_setup_mode"
	WSClients              Metric = "wing_gateway_ws_clients"
	WSBacklog              Metric = "wing_ws_send_backlog_bytes"
	WSBacklogMax           Metric = "wing_ws_send_backlog_max_bytes"
	RemoteToolHosts        Metric = "wing_remote_tool_hosts"
	Terminals              Metric = "wing_terminals"
	TerminalsReaped        Metric = "wing_terminals_reaped_total"
	DBReady                Metric = "wing_db_ready"
	DBSize                 Metric = "wing_db_size_bytes"
	SessionsLive           Metric = "wing_sessions_live"
	AsksOpen               Metric = "wing_asks_open"
	ProviderInflight       Metric = "wing_provider_inflight"
	ProcessStartTime       Metric = "wing_process_start_time_seconds"
	ProcessCPU             Metric = "wing_process_cpu_seconds_total"
	ProcessRSS             Metric = "wing_process_resident_memory_bytes"
	ProcessPeakRSS         Metric = "wing_process_resident_memory_peak_bytes"
	ProcessOpenFDs         Metric = "wing_process_open_fds"
	ProcessMaxFDs          Metric = "wing_process_max_fds"
	ProcessThreads         Metric = "wing_process_threads"

	GoHeapLiveBytes              Metric = "wing_go_heap_live_bytes"
	GoHeapObjectsBytes           Metric = "wing_go_heap_objects_bytes"
	GoHeapGoalBytes              Metric = "wing_go_heap_goal_bytes"
	GoHeapReleasedBytes          Metric = "wing_go_heap_released_bytes"
	GoHeapObjects                Metric = "wing_go_heap_objects"
	GoHeapAllocatedBytes         Metric = "wing_go_heap_allocated_bytes_total"
	GoHeapFreedBytes             Metric = "wing_go_heap_freed_bytes_total"
	GoGCCycles                   Metric = "wing_go_gc_cycles_total"
	GoGoroutines                 Metric = "wing_go_goroutines"
	GoMaxProcs                   Metric = "wing_go_gomaxprocs"
	GoGCPauses                   Metric = "wing_go_gc_pauses_total"
	GoGCPausesAtLeast            Metric = "wing_go_gc_pauses_at_least_total"
	GoSchedLatencySamples        Metric = "wing_go_sched_latency_samples_total"
	GoSchedLatencySamplesAtLeast Metric = "wing_go_sched_latency_samples_at_least_total"

	HostLoad               Metric = "wing_host_loadavg"
	HostMemoryTotal        Metric = "wing_host_memory_total_bytes"
	HostMemoryAvailable    Metric = "wing_host_memory_available_bytes"
	HostSwapTotal          Metric = "wing_host_swap_total_bytes"
	HostSwapUsed           Metric = "wing_host_swap_used_bytes"
	HomeDiskTotal          Metric = "wing_home_disk_total_bytes"
	HomeDiskFree           Metric = "wing_home_disk_free_bytes"
	EventLoopLag           Metric = "wing_event_loop_lag_seconds"
	EventLoopLagMax        Metric = "wing_event_loop_lag_max_seconds"
	EventLoopStallDumps    Metric = "wing_event_loop_stall_dumps_total"
	ScrapeDuration         Metric = "wing_metrics_scrape_duration_seconds"
	HTTPRequests           Metric = "wing_http_requests_total"
	HTTPDuration           Metric = "wing_http_request_duration_seconds"
	Turns                  Metric = "wing_turns_total"
	TurnDuration           Metric = "wing_turn_duration_seconds"
	LLMRounds              Metric = "wing_llm_rounds_per_turn"
	Interrupts             Metric = "wing_interrupts_total"
	UserMessages           Metric = "wing_user_messages_total"
	LLMCalls               Metric = "wing_llm_calls_total"
	LLMTokens              Metric = "wing_llm_tokens_total"
	LLMDuration            Metric = "wing_llm_duration_seconds"
	LLMFirstChunk          Metric = "wing_llm_first_chunk_seconds"
	LLMStopReasons         Metric = "wing_llm_stop_reasons_total"
	CacheVerdicts          Metric = "wing_cache_verdicts_total"
	CacheExpectedTokens    Metric = "wing_llm_cache_expected_tokens_total"
	ToolCalls              Metric = "wing_tool_calls_total"
	ToolDuration           Metric = "wing_tool_duration_seconds"
	AsideStarted           Metric = "wing_aside_started_total"
	AsideFinished          Metric = "wing_aside_finished_total"
	DreamStarted           Metric = "wing_dream_started_total"
	DreamFinished          Metric = "wing_dream_finished_total"
	DreamNotes             Metric = "wing_dream_notes_total"
	MemoryHits             Metric = "wing_memory_hits_total"
	MemoryReads            Metric = "wing_memory_reads_total"
	MemoryTraceAttribution Metric = "wing_memory_trace_attribution_ratio"
	AsksSettled            Metric = "wing_asks_settled_total"
	LLMErrors              Metric = "wing_llm_errors_total"
	LLMRetries             Metric = "wing_llm_retries_total"
	Errors                 Metric = "wing_errors_total"
	Compactions            Metric = "wing_compactions_total"
	CompactionStarted      Metric = "wing_compaction_started_total"
	CompactionGeneration   Metric = "wing_compaction_generation_total"
	CompactionOutput       Metric = "wing_compaction_output_total"
	CompactionDuration     Metric = "wing_compaction_duration_seconds"
	CompactionTokens       Metric = "wing_compaction_tokens_total"
	WakeDeliveries         Metric = "wing_wake_deliveries_total"
	WakeHeld               Metric = "wing_wake_held_total"
	WakeCyclesRejected     Metric = "wing_wake_cycles_rejected_total"
	AuthRejections         Metric = "wing_auth_rejections_total"
	EventBusEvents         Metric = "wing_event_bus_events_total"
	EventBusFanout         Metric = "wing_event_bus_fanout_seconds"
	EventBusSubscribers    Metric = "wing_event_bus_subscribers"
	WSClientsRecycled      Metric = "wing_ws_clients_recycled_total"
	WSOutboundBytes        Metric = "wing_ws_outbound_bytes_total"
	WSOutboundFrames       Metric = "wing_ws_outbound_frames_total"
	WSEventsChunked        Metric = "wing_ws_events_chunked_total"
	WSDelivery             Metric = "wing_ws_delivery_seconds"
	SessionsEvicted        Metric = "wing_sessions_evicted_total"
	SessionsArchived       Metric = "wing_sessions_archived_total"
	SessionHydrations      Metric = "wing_session_hydrations_total"
	SessionHydration       Metric = "wing_session_hydration_seconds"
	StoreAppend            Metric = "wing_store_append_seconds"
	StoreWrittenBytes      Metric = "wing_store_written_bytes_total"
	MediaUploads           Metric = "wing_media_uploads_total"
	MediaUploadBytes       Metric = "wing_media_upload_bytes_total"
	BackgroundFailures     Metric = "wing_background_job_failures_total"
	BackgroundDuration     Metric = "wing_background_job_duration_seconds"
	BackgroundSuccess      Metric = "wing_background_job_last_success_timestamp_seconds"
)

func declarations() []declaration {
	return []declaration{
		counter(MetricsSeriesDropped, "Series dropped because the metric family reached its limit", "family"),
		counter(MetricsCollectorErrors, "Errors while collecting metric samples", "collector"),
		gauge(BuildInfo, "Gateway build information", "version", "commit"),
		readout(GatewayUptime, "Gateway uptime in seconds"),
		readout(SetupMode, "Whether the gateway is in setup mode"),
		readout(WSClients, "Connected event WebSocket clients"),
		readout(WSBacklog, "Total bytes pending on event WebSockets"),
		readout(WSBacklogMax, "Largest per-client event WebSocket backlog in bytes"),
		readout(RemoteToolHosts, "Connected remote tool hosts"),
		readout(Terminals, "Registered terminals"),
		counter(TerminalsReaped, "Unwatched terminals reaped, by reason", "reason"),
		readout(DBReady, "Whether the process database is ready"),
		readout(DBSize, "Database file and WAL size in bytes"),
		readout(SessionsLive, "In-memory sessions by status", "status"),
		readout(AsksOpen, "Pending asks in live sessions"),
		readout(ProviderInflight, "In-flight LLM calls including retries", "provider"),
		readout(ProcessStartTime, "Gateway start time in Unix seconds"),
		cumulativeReadout(ProcessCPU, "Process CPU time in seconds"),
		readout(ProcessRSS, "Current process resident memory in bytes"),
		readout(ProcessPeakRSS, "Peak process resident memory in bytes"),
		readout(ProcessOpenFDs, "Open process file descriptors"),
		readout(ProcessMaxFDs, "Process file descriptor soft limit"),
		readout(ProcessThreads, "Active gateway threads"),
		readout(GoHeapLiveBytes, "Heap bytes marked live by the previous Go GC"),
		readout(GoHeapObjectsBytes, "Heap bytes occupied by live or unswept Go objects"),
		readout(GoHeapGoalBytes, "Go heap size target in bytes for the end of the GC cycle"),
		readout(GoHeapReleasedBytes, "Free Go heap bytes returned to the operating system"),
		readout(GoHeapObjects, "Live or unswept objects on the Go heap"),
		cumulativeReadout(GoHeapAllocatedBytes, "Total bytes allocated on the Go heap"),
		cumulativeReadout(GoHeapFreedBytes, "Total Go heap bytes freed by the garbage collector"),
		cumulativeReadout(GoGCCycles, "Completed Go garbage collection cycles"),
		readout(GoGoroutines, "Live Go goroutines"),
		readout(GoMaxProcs, "Maximum number of OS threads that can execute Go code simultaneously"),
		cumulativeReadout(GoGCPauses, "Go GC-related stop-the-world pauses"),
		cumulativeReadout(GoGCPausesAtLeast, "Go GC-related stop-the-world pauses at or above the threshold in seconds", "ge_seconds"),
		cumulativeReadout(GoSchedLatencySamples, "Samples of Go scheduler delay from runnable to running"),
		cumulativeReadout(GoSchedLatencySamplesAtLeast, "Go scheduler delay samples at or above the threshold in seconds", "ge_seconds"),
		readout(HostLoad, "Host load average", "period"),
		readout(HostMemoryTotal, "Total host memory in bytes"),
		readout(HostMemoryAvailable, "Available host memory in bytes"),
		readout(HostSwapTotal, "Total host swap in bytes"),
		readout(HostSwapUsed, "Used host swap in bytes"),
		readout(HomeDiskTotal, "Total capacity of the Wing home filesystem in bytes"),
		readout(HomeDiskFree, "Bytes available to Wing on its home filesystem"),
		readout(EventLoopLag, "Latest event loop heartbeat delay in seconds"),
		readout(EventLoopLagMax, "Maximum event loop heartbeat delay since the last scrape"),
		counter(EventLoopStallDumps, "Event loop stall stack dumps"),
		gauge(ScrapeDuration, "Time to render the previous scrape in seconds"),
		counter(HTTPRequests, "HTTP requests by method, route and status", "method", "route", "status"),
		histogram(HTTPDuration, "HTTP request duration in seconds by route", []float64{.005, .025, .1, .5, 2, 10, 60}, "route"),
		counter(Turns, "Completed turns by result", "subtype"),
		histogram(TurnDuration, "Turn duration from input commit to completion", []float64{1, 5, 15, 60, 300, 900, 3600}),
		histogram(LLMRounds, "Number of ReAct rounds per completed turn", []float64{1, 2, 3, 5, 8, 13, 21}),
		counter(Interrupts, "Session interrupts"),
		counter(UserMessages, "Accepted user inputs"),
		counter(LLMCalls, "LLM attempts reporting usage", "provider", "model"),
		counter(LLMTokens, "LLM tokens by kind (cached tokens are a subset of prompt tokens)", "provider", "model", "kind"),
		histogram(LLMDuration, "LLM call duration through the usage frame, including transport retries", []float64{.1, .5, 1, 2, 5, 10, 30, 60, 180, 600}, "provider", "model"),
		histogram(LLMFirstChunk, "Time to the first LLM chunk (response headers if the stream is empty)", []float64{.2, .5, 1, 2, 5, 10, 30, 60}, "provider", "model"),
		counter(LLMStopReasons, "Final stop reasons of completed LLM calls reporting usage", "reason"),
		counter(CacheVerdicts, "LLM prompt cache verdicts", "verdict"),
		counter(CacheExpectedTokens, "LLM prompt tokens expected to hit the cache"),
		counter(ToolCalls, "Tool calls by outcome", "tool", "outcome"),
		histogram(ToolDuration, "Duration of executed tool calls", []float64{.05, .2, 1, 5, 15, 60, 300}, "tool"),
		counter(AsideStarted, "Aside generations started", "purpose"),
		counter(AsideFinished, "Aside generation outcomes", "purpose", "outcome"),
		counter(DreamStarted, "Dream batches admitted"),
		counter(DreamFinished, "Dream batch outcomes (timeout means the Dream generation deadline expired)", "outcome"),
		counter(DreamNotes, "Dream candidate note outcomes", "outcome"),
		counter(MemoryHits, "Memory summaries returned by lists and searches", "source"),
		counter(MemoryReads, "Memory details returned by ID", "source"),
		gauge(MemoryTraceAttribution, "Fraction of trace actions with recorded attribution", "field"),
		counter(AsksSettled, "Ask rounds settled by state", "state"),
		counter(LLMErrors, "Final LLM failures by class", "class"),
		counter(LLMRetries, "LLM failures followed by retry backoff", "stage"),
		counter(Errors, "Errors by component and kind", "component", "kind"),
		counter(Compactions, "Compaction outcomes", "mode", "outcome"),
		counter(CompactionStarted, "Compaction generations started", "mode"),
		counter(CompactionGeneration, "Compaction generation outcomes", "mode", "outcome"),
		counter(CompactionOutput, "Compaction response formats", "mode", "format"),
		histogram(CompactionDuration, "Time spent in compaction calls", nil, "mode"),
		counter(CompactionTokens, "Tokens used by compaction calls", "mode", "kind"),
		cumulativeReadout(WakeDeliveries, "Wake message delivery attempts", "kind", "outcome"),
		cumulativeReadout(WakeHeld, "Done events held by the quiescence check"),
		cumulativeReadout(WakeCyclesRejected, "Self-directed wake registrations rejected by the cycle guard"),
		counter(AuthRejections, "HTTP requests rejected by gateway auth", "reason"),
		counter(EventBusEvents, "Events emitted through the event bus", "type"),
		histogram(EventBusFanout, "Time spent invoking event bus subscribers for one event", []float64{.0001, .00025, .0005, .001, .0025, .005, .01, .025, .05, .1, .25, .5, 1}),
		readout(EventBusSubscribers, "Current subscribers of the process event bus"),
		cumulativeReadout(WSClientsRecycled, "Event WS connections recycled", "reason"),
		cumulativeReadout(WSOutboundBytes, "UTF-8 bytes sent by the event WS sender"),
		cumulativeReadout(WSOutboundFrames, "Frames sent by the event WS sender"),
		cumulativeReadout(WSEventsChunked, "Event WS payloads split into multiple frames"),
		histogram(WSDelivery, "Time from scheduling an event to sending all its frames", nil),
		counter(SessionsEvicted, "Sessions evicted from memory", "reason"),
		counter(SessionsArchived, "Sessions moved into the archive", "trigger"),
		counter(SessionHydrations, "Sessions loaded into memory by resume"),
		histogram(SessionHydration, "Time to load and register a resumed session", nil),
		histogram(StoreAppend, "Time to serialize and write a history append batch", nil),
		counter(StoreWrittenBytes, "UTF-8 bytes committed to history logs"),
		counter(MediaUploads, "Successful media uploads"),
		counter(MediaUploadBytes, "Bytes accepted in successful media uploads"),
		counter(BackgroundFailures, "Background job executions that failed", "job"),
		gauge(BackgroundDuration, "Duration of the latest job execution", "job"),
		gauge(BackgroundSuccess, "Unix timestamp of the latest successful job execution", "job"),
	}
}
