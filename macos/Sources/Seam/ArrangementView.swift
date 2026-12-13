import SwiftUI
import SeamKit

/// Visual monitor arrangement and granular edge-segment seam editor.
struct ArrangementTab: View {
    let model: AppModel
    @Environment(\.colorScheme) private var colorScheme
    @State private var drafts: [SeamRuleInfo] = []
    @State private var baseline: [SeamRuleInfo] = []
    @State private var selectedIndex: Int?
    @State private var hasLoaded = false
    @State private var saving = false
    @State private var saveNotice: String?
    @State private var showDestinationSpan = false
    @State private var externalConflict = false

    private var localDisplays: [MonitorInfo] { model.status?.displays ?? [] }
    private var peers: [PeerInfo] { model.status?.peers ?? [] }
    private var dialablePeers: [PeerInfo] { peers.filter { $0.addr != nil } }
    private var savedSeams: [SeamRuleInfo] { model.status?.seams ?? [] }
    private var seamsDecodeError: String? { model.status?.seamsDecodeError }
    private var hasDecodeError: Bool { seamsDecodeError != nil }

    private var legacyFallbacks: [PeerInfo] {
        ArrangementLayout.legacyFallbackPeers(explicitSeams: drafts, peers: peers)
    }

    private var isLegacyMode: Bool {
        drafts.isEmpty && !legacyFallbacks.isEmpty
    }

    private var isDirty: Bool {
        hasLoaded && !Self.rulesMatch(drafts, baseline)
    }

    private var hasExternalConflict: Bool {
        externalConflict && isDirty
    }

    private var validation: SeamValidation {
        ArrangementLayout.validate(rules: drafts, localDisplays: localDisplays, peers: peers)
    }

    private var disconnectedLocalRules: [(index: Int, rule: SeamRuleInfo)] {
        drafts.enumerated().compactMap { idx, rule in
            ArrangementLayout.resolveLocalMonitor(rule.monitor, in: localDisplays) == nil
                ? (idx, rule)
                : nil
        }
    }

    private var distinctDraftPeers: [String] {
        var seen = Set<String>()
        var ordered: [String] = []
        for rule in drafts where seen.insert(rule.peer).inserted {
            ordered.append(rule.peer)
        }
        return ordered
    }

    private var primaryDialablePeerName: String? {
        distinctDraftPeers.first { name in
            peers.first(where: { $0.name == name })?.addr != nil
        } ?? distinctDraftPeers.first
    }

    var body: some View {
        VStack(spacing: 0) {
            if model.status == nil {
                ContentUnavailableView(
                    model.connection == .connecting ? "Connecting to daemon" : model.summary,
                    systemImage: "rectangle.3.group",
                    description: Text("Displays and seam arrangements appear when the daemon is running.")
                )
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else if localDisplays.isEmpty {
                VStack(spacing: 0) {
                    if let decodeError = seamsDecodeError {
                        decodeErrorBanner(decodeError)
                            .padding(.horizontal, 20)
                            .padding(.top, 4)
                    }
                    ContentUnavailableView(
                        "No displays detected",
                        systemImage: "display.trianglebadge.exclamationmark",
                        description: Text("This Mac has not reported any active displays yet.")
                    )
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            } else if peers.isEmpty && drafts.isEmpty && !hasDecodeError {
                ContentUnavailableView {
                    Label("No peers paired", systemImage: "display.2")
                } description: {
                    Text("Pair another machine in Peers to arrange displays and configure crossing zones.")
                } actions: {
                    Button("Open Peers") {
                        model.selectedSettingsTab = "peers"
                    }
                    .buttonStyle(.borderedProminent)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                ScrollView {
                    VStack(alignment: .leading, spacing: 10) {
                        Text(drafts.isEmpty && !isLegacyMode
                             ? "Add a seam to choose where the pointer crosses to another machine."
                             : "Drag a machine to a Mac display edge. Drag the handles to resize the crossing.")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            .lineLimit(2)

                        if let decodeError = seamsDecodeError {
                            decodeErrorBanner(decodeError)
                        }

                        ArrangementCanvas(
                            localDisplays: localDisplays,
                            peers: peers,
                            drafts: $drafts,
                            selectedIndex: $selectedIndex,
                            interactionDisabled: hasDecodeError,
                            onMutate: handleMutation
                        )
                        .frame(height: 224)

                        if !disconnectedLocalRules.isEmpty {
                            disconnectedLocalBanner
                        }

                        if isLegacyMode {
                            legacyModeCard
                        } else if drafts.isEmpty {
                            emptySeamsCard
                        } else {
                            seamsSection
                        }

                        if let idx = selectedIndex, drafts.indices.contains(idx) {
                            let activeRule = drafts[idx]
                            let canPromote = distinctDraftPeers.count > 1 && activeRule.peer != distinctDraftPeers.first
                            SeamInspector(
                                index: idx,
                                rule: $drafts[idx],
                                localDisplays: localDisplays,
                                peers: dialablePeers.isEmpty ? peers : dialablePeers,
                                showDestinationSpan: $showDestinationSpan,
                                canPromotePeer: canPromote,
                                isDraft: !savedSeams.contains { $0.matchesRule(activeRule) },
                                disabled: hasDecodeError,
                                onPromotePeer: { promotePeerToPrimary(activeRule.peer, selectedRuleIndex: idx) },
                                onRemove: { removeSeam(at: idx) },
                                onMutate: handleMutation
                            )
                        }

                        validationMessages
                    }
                    .padding(.horizontal, 20)
                    .padding(.top, 2)
                    .padding(.bottom, 12)
                }

                Divider()
                if isDirty, let error = model.lastError {
                    CommandErrorLabel(message: error)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.horizontal, 20)
                        .padding(.top, 8)
                }
                footerBar
            }
        }
        .onAppear {
            guard model.status != nil else { return }
            if !hasLoaded {
                syncFromDaemon(force: true)
            } else if !isDirty {
                syncFromDaemon(force: false)
            }
        }
        .onChange(of: model.status?.seams) { _, _ in
            guard !saving, !hasDecodeError, model.status != nil else { return }
            if !hasLoaded {
                syncFromDaemon(force: true)
            } else if !isDirty {
                syncFromDaemon(force: false)
            } else {
                externalConflict = !Self.rulesMatch(savedSeams, baseline)
            }
        }
        .onChange(of: hasDecodeError) { _, unreadable in
            guard !unreadable, !saving, model.status != nil else { return }
            if isDirty {
                externalConflict = !Self.rulesMatch(savedSeams, baseline)
            } else {
                syncFromDaemon(force: true)
            }
        }
        .onChange(of: model.status?.displays) { _, _ in
            if !hasLoaded && model.status != nil {
                syncFromDaemon(force: true)
            }
        }
        .onChange(of: model.status == nil) { _, isDisconnected in
            if !isDisconnected && (!hasLoaded || !isDirty) {
                syncFromDaemon(force: true)
            }
        }
        .task(id: saveNotice) {
            guard saveNotice != nil else { return }
            do { try await Task.sleep(for: .seconds(3)) } catch { return }
            saveNotice = nil
        }
    }

    // MARK: Sections

    private func decodeErrorBanner(_ message: String) -> some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(.red)
                .padding(.top, 1)
            VStack(alignment: .leading, spacing: 3) {
                Text("Could not read saved seams from daemon")
                    .font(.callout.weight(.semibold))
                Text("\(message) Saving is disabled so your existing configuration is not overwritten.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Spacer(minLength: 0)
        }
        .padding(10)
        .background(Color.red.opacity(0.08), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(Color.red.opacity(0.28), lineWidth: 1)
        )
    }

    private var disconnectedLocalBanner: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Image(systemName: "display.trianglebadge.exclamationmark")
                    .foregroundStyle(.orange)
                    .font(.callout)
                Text(disconnectedLocalRules.count == 1
                     ? "1 seam references a disconnected Mac display (kept until reconnected):"
                     : "\(disconnectedLocalRules.count) seams reference disconnected Mac displays (kept until reconnected):")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer(minLength: 0)
            }
            FlowLayout(horizontalSpacing: 6, verticalSpacing: 6) {
                ForEach(disconnectedLocalRules, id: \.index) { item in
                    let isSelected = selectedIndex == item.index
                    Button {
                        selectedIndex = item.index
                    } label: {
                        HStack(spacing: 5) {
                            Circle()
                                .fill(Color.orange)
                                .frame(width: 6, height: 6)
                            Text("\(item.rule.monitorName ?? item.rule.monitor) · \(item.rule.edge.label) \u{2192} \(item.rule.peer)")
                                .font(.caption)
                                .lineLimit(1)
                        }
                        .padding(.horizontal, 8)
                        .padding(.vertical, 4)
                        .background(
                            Capsule().fill(isSelected ? Color.orange.opacity(0.20) : Color.orange.opacity(0.10))
                        )
                        .overlay(
                            Capsule().strokeBorder(isSelected ? Color.orange : Color.orange.opacity(0.35), lineWidth: 1)
                        )
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Select disconnected seam on \(item.rule.monitorName ?? item.rule.monitor) to \(item.rule.peer)")
                }
            }
        }
        .padding(10)
        .background(Color.orange.opacity(0.07), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .strokeBorder(Color.orange.opacity(0.24), lineWidth: 1)
        )
    }

    private var cardBackground: some View {
        RoundedRectangle(cornerRadius: 10, style: .continuous)
            .fill(colorScheme == .dark ? Color.white.opacity(0.055) : Color(nsColor: .controlBackgroundColor))
    }

    private var cardBorderColor: Color {
        colorScheme == .dark ? Color.white.opacity(0.10) : Color(nsColor: .separatorColor).opacity(0.55)
    }

    private var legacyModeCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .top, spacing: 10) {
                Image(systemName: "rectangle.split.2x1")
                    .font(.title3)
                    .foregroundStyle(.secondary)
                    .frame(width: 24)
                    .padding(.top, 1)
                VStack(alignment: .leading, spacing: 2) {
                    Text("Whole screen edges")
                        .font(.subheadline.weight(.semibold))
                    Text("Choose a side in Peers. Customize a seam to limit crossing to part of one display.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                Spacer(minLength: 0)
            }
            HStack(spacing: 8) {
                Button("Customize Seams") {
                    promoteLegacyToDrafts()
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.small)
                .disabled(hasDecodeError)

                Button {
                    addSeam()
                } label: {
                    Label("Add Seam", systemImage: "plus")
                }
                .controlSize(.small)
                .disabled(peers.isEmpty || hasDecodeError)
            }
            .padding(.leading, 34)
        }
        .padding(14)
        .background(cardBackground)
        .overlay(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .strokeBorder(cardBorderColor, lineWidth: 1)
        )
    }

    private var emptySeamsCard: some View {
        HStack(alignment: .center, spacing: 14) {
            Image(systemName: "rectangle.3.group")
                .font(.title3)
                .foregroundStyle(.secondary)
                .frame(width: 24)
            VStack(alignment: .leading, spacing: 2) {
                Text("No seams configured")
                    .font(.subheadline.weight(.semibold))
                Text("Add a seam to choose which edge segment of a Mac display crosses to a paired machine.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            Spacer(minLength: 8)
            Button {
                addSeam()
            } label: {
                Label("Add Seam", systemImage: "plus")
            }
            .buttonStyle(.borderedProminent)
            .controlSize(.small)
            .disabled(peers.isEmpty || hasDecodeError)
        }
        .padding(14)
        .background(cardBackground)
        .overlay(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .strokeBorder(cardBorderColor, lineWidth: 1)
        )
    }

    private var seamsSection: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .center, spacing: 8) {
                Text("Crossing zones")
                    .font(.headline)
                Spacer(minLength: 8)
                Button {
                    addSeam()
                } label: {
                    Label("Add Seam", systemImage: "plus")
                }
                .controlSize(.small)
                .disabled(peers.isEmpty || hasDecodeError || drafts.count >= ArrangementLayout.maxSeams)
            }

            FlowLayout(horizontalSpacing: 6, verticalSpacing: 6) {
                ForEach(Array(drafts.enumerated()), id: \.offset) { idx, rule in
                    seamChip(index: idx, rule: rule)
                }
            }

            if !legacyFallbacks.isEmpty {
                HStack(spacing: 6) {
                    let names = legacyFallbacks.map(\.name).joined(separator: ", ")
                    Text("\(names) still uses whole-edge routing from Peers.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Button("Customize") {
                        promoteRemainingLegacyPeers()
                    }
                    .buttonStyle(.link)
                    .font(.caption)
                    .disabled(hasDecodeError)
                }
            }

            if distinctDraftPeers.count > 1, let primary = primaryDialablePeerName {
                HStack(spacing: 6) {
                    Image(systemName: "info.circle")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Text("Seam connects to one active peer at a time, prioritizing the first dialable peer (\(primary)).")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
        }
    }

    private func seamChip(index idx: Int, rule: SeamRuleInfo) -> some View {
        let selected = selectedIndex == idx
        let dotColor = statusColor(for: rule)
        let title = chipLabel(rule)
        let startPct = Int((rule.start * 100).rounded())
        let endPct = Int((rule.end * 100).rounded())
        return Button {
            selectedIndex = idx
        } label: {
            HStack(spacing: 6) {
                Circle()
                    .fill(dotColor)
                    .frame(width: 6.5, height: 6.5)
                    .accessibilityHidden(true)
                Text(title)
                    .font(.callout.weight(selected ? .medium : .regular))
                    .lineLimit(1)
                    .truncationMode(.middle)
                Text("\(startPct)–\(endPct)%")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .fixedSize()
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 5)
            .background(
                Capsule(style: .continuous).fill(
                    selected
                        ? Color.accentColor.opacity(colorScheme == .dark ? 0.22 : 0.16)
                        : (colorScheme == .dark ? Color.white.opacity(0.06) : Color(nsColor: .controlBackgroundColor))
                )
            )
            .overlay(
                Capsule(style: .continuous).strokeBorder(
                    selected
                        ? Color.accentColor
                        : (colorScheme == .dark ? Color.white.opacity(0.14) : Color(nsColor: .separatorColor).opacity(0.65)),
                    lineWidth: selected ? 1.5 : 1
                )
            )
            .contentShape(Capsule(style: .continuous))
        }
        .buttonStyle(.plain)
        .accessibilityLabel("\(title), \(startPct) to \(endPct) percent, \(statusAccessibilityText(for: rule))")
        .accessibilityAddTraits(selected ? .isSelected : [])
    }

    @ViewBuilder
    private var validationMessages: some View {
        if !validation.errors.isEmpty {
            VStack(alignment: .leading, spacing: 4) {
                ForEach(validation.errors, id: \.self) { msg in
                    Label(msg, systemImage: "xmark.octagon.fill")
                        .font(.callout)
                        .foregroundStyle(.red)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Color.red.opacity(0.07), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .strokeBorder(Color.red.opacity(0.24), lineWidth: 1)
            )
        }
        if !validation.warnings.isEmpty {
            VStack(alignment: .leading, spacing: 4) {
                ForEach(validation.warnings, id: \.self) { msg in
                    Label(msg, systemImage: "exclamationmark.triangle.fill")
                        .font(.callout)
                        .foregroundStyle(.orange)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
    }

    private var footerBar: some View {
        HStack(spacing: 10) {
            footerLeadingStatus
            Spacer(minLength: 8)
            if hasExternalConflict && !hasDecodeError {
                HStack(spacing: 6) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.caption)
                        .foregroundStyle(.orange)
                    Text("Changed externally")
                        .font(.callout.weight(.medium))
                        .foregroundStyle(.orange)
                    Button("Reload") {
                        syncFromDaemon(force: true)
                        saveNotice = nil
                        model.clearSeamError()
                    }
                    .controlSize(.small)
                    .disabled(saving)
                    Button("Keep My Edits") {
                        baseline = savedSeams
                        externalConflict = false
                    }
                    .buttonStyle(.link)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .disabled(saving)
                    .help("Keep your current edits and re-enable Apply")
                }
            }
            if isDirty && !hasExternalConflict && !hasDecodeError {
                Button("Revert") {
                    syncFromDaemon(force: true)
                    saveNotice = nil
                    model.clearSeamError()
                }
                .disabled(saving)
            }
            let retry = isDirty && model.lastError != nil
            Button(saving ? "Applying…" : (retry ? "Try Again" : "Apply")) {
                applyDrafts()
            }
            .buttonStyle(.borderedProminent)
            .disabled(!isDirty || !validation.isValid || saving || hasDecodeError || hasExternalConflict)
        }
        .padding(.horizontal, 20)
        .padding(.vertical, 10)
    }

    @ViewBuilder
    private var footerLeadingStatus: some View {
        if hasDecodeError {
            Label("Config unreadable", systemImage: "xmark.octagon.fill")
                .font(.callout)
                .foregroundStyle(.red)
                .lineLimit(1)
        } else if let firstError = validation.errors.first {
            Label(firstError, systemImage: "xmark.octagon.fill")
                .font(.callout)
                .foregroundStyle(.red)
                .lineLimit(1)
                .truncationMode(.tail)
        } else {
            HStack(spacing: 6) {
                if saving {
                    ProgressView()
                        .controlSize(.mini)
                    Text("Applying…")
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.secondary)
                } else if isDirty {
                    statusPill(text: "Unsaved changes", color: .orange)
                } else if let notice = saveNotice {
                    statusPill(text: notice, color: .green)
                } else {
                    statusPill(text: drafts.isEmpty && !isLegacyMode ? "No seams" : "Saved", color: .secondary)
                }
                if !hasExternalConflict {
                    Text("·")
                        .font(.caption)
                        .foregroundStyle(.tertiary)
                    Text("⌃⌥ Esc returns to this Mac")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.tail)
                }
            }
        }
    }

    private func statusPill(text: String, color: Color) -> some View {
        HStack(spacing: 5) {
            Circle()
                .fill(color)
                .frame(width: 6.5, height: 6.5)
                .accessibilityHidden(true)
            Text(text)
                .font(.caption.weight(.medium))
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
    }

    // MARK: Actions & State Helpers

    private static func rulesMatch(_ lhs: [SeamRuleInfo], _ rhs: [SeamRuleInfo]) -> Bool {
        lhs.count == rhs.count && zip(lhs, rhs).allSatisfy { $0.matchesRule($1) }
    }

    private func syncFromDaemon(force: Bool) {
        guard model.status != nil, !hasDecodeError else { return }
        if force || !isDirty {
            drafts = savedSeams
            baseline = savedSeams
            externalConflict = false
            if drafts.isEmpty {
                selectedIndex = nil
            } else if let idx = selectedIndex, drafts.indices.contains(idx) {
                selectedIndex = idx
            } else {
                selectedIndex = 0
            }
            hasLoaded = true
        }
    }

    private func handleMutation() {
        saveNotice = nil
        if model.lastError != nil {
            model.clearSeamError()
        }
        if isDirty {
            externalConflict = !Self.rulesMatch(savedSeams, baseline)
        } else {
            externalConflict = false
        }
    }

    private func promoteLegacyToDrafts() {
        let converted = legacyFallbacks.compactMap {
            ArrangementLayout.legacyPreviewRule(peer: $0, localDisplays: localDisplays)
        }
        drafts = converted
        selectedIndex = drafts.isEmpty ? nil : 0
        handleMutation()
    }

    private func promoteRemainingLegacyPeers() {
        let converted = legacyFallbacks.compactMap {
            ArrangementLayout.legacyPreviewRule(peer: $0, localDisplays: localDisplays)
        }
        guard !converted.isEmpty else { return }
        let firstNew = drafts.count
        drafts.append(contentsOf: converted)
        selectedIndex = firstNew
        handleMutation()
    }

    private func removeSeam(at idx: Int) {
        guard drafts.indices.contains(idx) else { return }
        drafts.remove(at: idx)
        selectedIndex = drafts.isEmpty ? nil : min(idx, drafts.count - 1)
        handleMutation()
    }

    private func promotePeerToPrimary(_ peerName: String, selectedRuleIndex: Int) {
        guard drafts.indices.contains(selectedRuleIndex) else { return }
        var matching: [(Int, SeamRuleInfo)] = []
        var others: [(Int, SeamRuleInfo)] = []
        for (idx, rule) in drafts.enumerated() {
            if rule.peer == peerName {
                matching.append((idx, rule))
            } else {
                others.append((idx, rule))
            }
        }
        let reordered = matching + others
        drafts = reordered.map(\.1)
        if let newPos = reordered.firstIndex(where: { $0.0 == selectedRuleIndex }) {
            selectedIndex = newPos
        } else {
            selectedIndex = 0
        }
        handleMutation()
    }

    private func addSeam() {
        let main = localDisplays.first(where: \.primary) ?? localDisplays.first
        let targetPeer = dialablePeers.first ?? peers.first
        guard let targetPeer else { return }

        // Prefer an exposed outer edge on the main display that does not already have a seam.
        let preferredEdges: [SeamEdge] = [.bottom, .right, .left, .top]
        let chosenEdge: SeamEdge = {
            guard let main else { return .bottom }
            let mainCanon = ArrangementLayout.canonicalLocalMonitor(main.id, in: localDisplays)
            let unusedExposed = preferredEdges.first { edge in
                let exposed = ArrangementLayout.exposedIntervals(for: main, edge: edge, in: localDisplays)
                guard !exposed.isEmpty else { return false }
                return !drafts.contains {
                    ArrangementLayout.canonicalLocalMonitor($0.monitor, in: localDisplays) == mainCanon
                        && $0.edge == edge
                }
            }
            if let unusedExposed { return unusedExposed }
            let anyExposed = preferredEdges.first { edge in
                !ArrangementLayout.exposedIntervals(for: main, edge: edge, in: localDisplays).isEmpty
            }
            return anyExposed ?? .bottom
        }()

        let (start, end): (Double, Double) = if let main {
            ArrangementLayout.matchPeerSegment(source: main, edge: chosenEdge, peer: targetPeer, peerMonitorId: nil)
        } else {
            (0.25, 0.75)
        }
        let realRemoteMonitors = targetPeer.monitors.filter { !ArrangementLayout.isSyntheticMonitorId($0.id) }
        let autoRemote = realRemoteMonitors.count == 1 ? realRemoteMonitors.first : nil
        let rule = SeamRuleInfo(
            monitor: main?.id ?? "main",
            monitorName: main?.name,
            edge: chosenEdge,
            start: start,
            end: end,
            peer: targetPeer.name,
            peerMonitor: autoRemote?.id,
            peerMonitorName: autoRemote?.name,
            peerEdge: chosenEdge.opposite,
            peerStart: 0.0,
            peerEnd: 1.0,
            active: targetPeer.connected,
            status: targetPeer.connected ? .active : .peerOffline
        )
        drafts.append(rule)
        selectedIndex = drafts.count - 1
        handleMutation()
    }

    private func applyDrafts() {
        guard !hasDecodeError, !hasExternalConflict else { return }
        saving = true
        let toSave = drafts
        Task {
            let ok = await model.saveSeams(toSave)
            saving = false
            if ok {
                let latestDaemonSeams = model.status?.seams ?? toSave
                baseline = latestDaemonSeams
                externalConflict = false
                if Self.rulesMatch(drafts, toSave) {
                    drafts = latestDaemonSeams
                    if drafts.isEmpty {
                        selectedIndex = nil
                    } else if let idx = selectedIndex, !drafts.indices.contains(idx) {
                        selectedIndex = drafts.count - 1
                    }
                    saveNotice = "Saved"
                }
            }
        }
    }

    private func chipLabel(_ r: SeamRuleInfo) -> String {
        let mon = ArrangementLayout.resolveLocalMonitor(r.monitor, in: localDisplays)?.name
            ?? r.monitorName ?? r.monitor
        return "\(mon) · \(r.edge.label) \u{2192} \(r.peer)"
    }

    private func statusColor(for r: SeamRuleInfo) -> Color {
        let monOk = ArrangementLayout.resolveLocalMonitor(r.monitor, in: localDisplays) != nil
        let peerInfo = peers.first(where: { $0.name == r.peer })
        let peerOk = peerInfo?.connected == true
        let remoteMonOk = ArrangementLayout.isRemoteMonitorOnline(r.peerMonitor, in: peerInfo)
        if !monOk { return .orange }
        if !peerOk { return .secondary.opacity(0.6) }
        return remoteMonOk ? .green : .orange
    }

    private func statusAccessibilityText(for r: SeamRuleInfo) -> String {
        if ArrangementLayout.resolveLocalMonitor(r.monitor, in: localDisplays) == nil {
            return "Mac display disconnected"
        }
        guard let peerInfo = peers.first(where: { $0.name == r.peer }) else {
            return "peer missing"
        }
        if !peerInfo.connected { return "peer offline" }
        if !ArrangementLayout.isRemoteMonitorOnline(r.peerMonitor, in: peerInfo) {
            return "peer display disconnected"
        }
        return "active"
    }
}

// MARK: Compact Formatting Helpers

private func compactResolution(_ mon: MonitorInfo, includeScale: Bool = false) -> String {
    let base = "\(Int(mon.width.rounded()))\u{00D7}\(Int(mon.height.rounded()))"
    if includeScale && abs(mon.scale - 1.0) > 0.01 {
        let s = mon.scale.rounded() == mon.scale ? "\(Int(mon.scale))x" : String(format: "%.2gx", mon.scale)
        return "\(base) @\(s)"
    }
    return base
}

private func conciseRemoteMonitorName(_ mon: MonitorInfo) -> String {
    let trimmedName = mon.name.trimmingCharacters(in: .whitespacesAndNewlines)
    let trimmedId = mon.id.trimmingCharacters(in: .whitespacesAndNewlines)
    return trimmedName.isEmpty ? trimmedId : trimmedName
}

private extension ArrangementProjection {
    func viewRect(_ r: DisplayRect) -> CGRect {
        let v = toView(r)
        return CGRect(x: v.x, y: v.y, width: v.width, height: v.height)
    }
}

// MARK: Interactive 2D Canvas

private struct ArrangementCanvas: View {
    let localDisplays: [MonitorInfo]
    let peers: [PeerInfo]
    @Binding var drafts: [SeamRuleInfo]
    @Binding var selectedIndex: Int?
    let interactionDisabled: Bool
    let onMutate: () -> Void

    @Environment(\.colorScheme) private var colorScheme
    @State private var draggingRuleIdx: Int?
    @State private var dragStartWorldRect: DisplayRect?
    @State private var dragStartChannel: CGSize = .zero
    @State private var liveDragTranslation: CGSize = .zero
    @State private var liveSnap: SnapResult?
    @State private var frozenProjection: ArrangementProjection?

    private static let channelGap: CGFloat = 6
    private static let canvasCoordSpace = "seam-canvas"

    private enum HandleEnd { case start, end }

    private struct AttachedRule {
        let index: Int
        let rule: SeamRuleInfo
        let isLegacyFallback: Bool
        let sourceMonitor: MonitorInfo
    }

    private var effectiveRules: [SeamRuleInfo] {
        ArrangementLayout.effectivePreviewRules(
            explicitSeams: drafts,
            peers: peers,
            localDisplays: localDisplays
        )
    }

    private var attachedRules: [AttachedRule] {
        effectiveRules.enumerated().compactMap { idx, rule in
            guard let mon = ArrangementLayout.resolveLocalMonitor(rule.monitor, in: localDisplays) else {
                return nil
            }
            return AttachedRule(
                index: idx,
                rule: rule,
                isLegacyFallback: idx >= drafts.count,
                sourceMonitor: mon
            )
        }
    }

    var body: some View {
        GeometryReader { geo in
            let viewport = geo.size
            let projection = frozenProjection ?? makeProjection(viewport: viewport)

            ZStack(alignment: .topLeading) {
                // Crisp light/dark adaptive recessed canvas surface
                RoundedRectangle(cornerRadius: 12, style: .continuous)
                    .fill(Color(nsColor: .windowBackgroundColor))
                    .overlay(
                        RoundedRectangle(cornerRadius: 12, style: .continuous)
                            .fill(Color.black.opacity(colorScheme == .dark ? 0.36 : 0.045))
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 12, style: .continuous)
                            .strokeBorder(
                                colorScheme == .dark ? Color.white.opacity(0.08) : Color.black.opacity(0.10),
                                lineWidth: 1
                            )
                    )
                    .zIndex(0)

                // Subtle reference dot grid
                Canvas { ctx, size in
                    let step: CGFloat = 18
                    var path = Path()
                    var x: CGFloat = step
                    while x < size.width {
                        var y: CGFloat = step
                        while y < size.height {
                            path.addEllipse(in: CGRect(x: x - 0.65, y: y - 0.65, width: 1.3, height: 1.3))
                            y += step
                        }
                        x += step
                    }
                    ctx.fill(path, with: .color(
                        colorScheme == .dark ? Color.white.opacity(0.09) : Color.black.opacity(0.10)
                    ))
                }
                .allowsHitTesting(false)
                .zIndex(0.5)

                // Local Mac displays
                ForEach(localDisplays) { mon in
                    let r = projection.viewRect(mon.rect)
                    localDisplayTile(mon, rect: r)
                        .zIndex(1)
                }

                // Peer monitor tiles (offset outward by 6pt visual channel)
                ForEach(attachedRules, id: \.index) { item in
                    let idx = item.index
                    let rule = item.rule
                    let isDraggingThis = draggingRuleIdx == idx
                    let isSelected = !item.isLegacyFallback && selectedIndex == idx
                    let peerInfo = peers.first(where: { $0.name == rule.peer })
                    let isAvailable = isRouteAvailable(rule: rule, peer: peerInfo)

                    let viewRect: CGRect = {
                        if isDraggingThis, let base = dragStartWorldRect {
                            let baseView = projection.viewRect(base)
                            return baseView.offsetBy(
                                dx: dragStartChannel.width + liveDragTranslation.width,
                                dy: dragStartChannel.height + liveDragTranslation.height
                            )
                        }
                        let worldRect = ArrangementLayout.peerTileRect(
                            for: rule,
                            localDisplays: localDisplays,
                            peers: peers
                        )
                        let ch = channelOffset(for: rule.edge, distance: Self.channelGap)
                        return projection.viewRect(worldRect).offsetBy(dx: ch.width, dy: ch.height)
                    }()

                    let tileZ: Double = if isDraggingThis {
                        15
                    } else if isSelected {
                        6
                    } else if isAvailable {
                        3
                    } else {
                        2
                    }

                    peerDisplayTile(
                        rule: rule,
                        peer: peerInfo,
                        rect: viewRect,
                        selected: isSelected,
                        dragging: isDraggingThis,
                        isLegacyFallback: item.isLegacyFallback,
                        isAvailable: isAvailable
                    )
                    .zIndex(tileZ)
                    .gesture(
                        DragGesture(minimumDistance: 2, coordinateSpace: .named(Self.canvasCoordSpace))
                            .onChanged { value in
                                guard !interactionDisabled else { return }
                                if draggingRuleIdx != idx {
                                    frozenProjection = projection
                                    draggingRuleIdx = idx
                                    dragStartWorldRect = ArrangementLayout.peerTileRect(
                                        for: rule,
                                        localDisplays: localDisplays,
                                        peers: peers
                                    )
                                    dragStartChannel = channelOffset(for: rule.edge, distance: Self.channelGap)
                                    if !item.isLegacyFallback {
                                        selectedIndex = idx
                                    }
                                }
                                guard let base = dragStartWorldRect else { return }
                                let activeProj = frozenProjection ?? projection
                                liveDragTranslation = value.translation
                                let delta = activeProj.toWorldDelta(
                                    dx: Double(value.translation.width),
                                    dy: Double(value.translation.height)
                                )
                                let moved = DisplayRect(
                                    x: base.x + delta.dx,
                                    y: base.y + delta.dy,
                                    width: base.width,
                                    height: base.height
                                )
                                liveSnap = ArrangementLayout.snapPeerTile(
                                    dragged: moved,
                                    localDisplays: localDisplays,
                                    existingRule: rule
                                )
                            }
                            .onEnded { _ in
                                if let snap = liveSnap, !interactionDisabled {
                                    commitSnap(snap, item: item)
                                }
                                draggingRuleIdx = nil
                                dragStartWorldRect = nil
                                dragStartChannel = .zero
                                liveDragTranslation = .zero
                                liveSnap = nil
                                frozenProjection = nil
                            }
                    )
                    .onTapGesture {
                        if !item.isLegacyFallback {
                            selectedIndex = idx
                        }
                    }
                }

                // Live snap ghost preview
                if let snap = liveSnap {
                    let ghostCh = channelOffset(for: snap.edge, distance: Self.channelGap)
                    let ghost = projection.viewRect(snap.tileRect).offsetBy(dx: ghostCh.width, dy: ghostCh.height)
                    RoundedRectangle(cornerRadius: 7, style: .continuous)
                        .fill(Color.accentColor.opacity(0.08))
                        .overlay(
                            RoundedRectangle(cornerRadius: 7, style: .continuous)
                                .strokeBorder(Color.accentColor, style: StrokeStyle(lineWidth: 1.75, dash: [5, 3]))
                        )
                        .frame(width: max(24, ghost.width), height: max(18, ghost.height))
                        .position(x: ghost.midX, y: ghost.midY)
                        .allowsHitTesting(false)
                        .zIndex(12)

                    if let mon = localDisplays.first(where: { $0.id == snap.monitorId }) {
                        seamSegmentStrip(
                            monRect: projection.viewRect(mon.rect),
                            edge: snap.edge,
                            start: snap.start,
                            end: snap.end,
                            highlighted: true,
                            available: true
                        )
                        .allowsHitTesting(false)
                        .zIndex(13)
                    }
                }

                // Active seam strips + start/end drag handles inside the 6pt channel
                ForEach(attachedRules, id: \.index) { item in
                    let idx = item.index
                    let rule = item.rule
                    if draggingRuleIdx != idx {
                        let monView = projection.viewRect(item.sourceMonitor.rect)
                        let isSelected = !item.isLegacyFallback && selectedIndex == idx
                        let peerInfo = peers.first(where: { $0.name == rule.peer })
                        let isAvailable = isRouteAvailable(rule: rule, peer: peerInfo)

                        seamSegmentStrip(
                            monRect: monView,
                            edge: rule.edge,
                            start: rule.start,
                            end: rule.end,
                            highlighted: isSelected,
                            available: isAvailable
                        )
                        .allowsHitTesting(false)
                        .zIndex(isSelected ? 7 : 4)

                        if isSelected && !interactionDisabled && drafts.indices.contains(idx) {
                            let spanLen = rule.edge.isHorizontal
                                ? CGFloat(rule.end - rule.start) * monView.width
                                : CGFloat(rule.end - rule.start) * monView.height
                            let nudge: CGFloat = spanLen < 16 ? min(5, (16 - spanLen) / 2) : 0

                            segmentHandle(
                                monRect: monView,
                                edge: rule.edge,
                                frac: rule.start,
                                axisOffset: -nudge,
                                available: isAvailable,
                                label: "Seam start handle"
                            )
                            .zIndex(9)
                            .gesture(
                                handleDrag(
                                    idx: idx,
                                    sourceMonitor: item.sourceMonitor,
                                    edge: rule.edge,
                                    end: .start,
                                    baseProjection: projection
                                )
                            )

                            segmentHandle(
                                monRect: monView,
                                edge: rule.edge,
                                frac: rule.end,
                                axisOffset: nudge,
                                available: isAvailable,
                                label: "Seam end handle"
                            )
                            .zIndex(9)
                            .gesture(
                                handleDrag(
                                    idx: idx,
                                    sourceMonitor: item.sourceMonitor,
                                    edge: rule.edge,
                                    end: .end,
                                    baseProjection: projection
                                )
                            )
                        }
                    }
                }
            }
            .coordinateSpace(name: Self.canvasCoordSpace)
            .clipShape(RoundedRectangle(cornerRadius: 12, style: .continuous))
        }
    }

    // MARK: Drag Commit & Handle Gestures

    private func commitSnap(_ snap: SnapResult, item: AttachedRule) {
        var updated = item.rule
        updated.monitor = snap.monitorId
        updated.monitorName = snap.monitorName
        updated.edge = snap.edge
        updated.start = snap.start
        updated.end = snap.end
        updated.peerEdge = snap.peerEdge

        if item.isLegacyFallback {
            drafts.append(updated)
            selectedIndex = drafts.count - 1
        } else if drafts.indices.contains(item.index) {
            drafts[item.index] = updated
            selectedIndex = item.index
        } else {
            drafts.append(updated)
            selectedIndex = drafts.count - 1
        }
        onMutate()
    }

    private func handleDrag(
        idx: Int,
        sourceMonitor: MonitorInfo,
        edge: SeamEdge,
        end: HandleEnd,
        baseProjection: ArrangementProjection
    ) -> some Gesture {
        DragGesture(minimumDistance: 1, coordinateSpace: .named(Self.canvasCoordSpace))
            .onChanged { value in
                guard !interactionDisabled, drafts.indices.contains(idx) else { return }
                if frozenProjection == nil { frozenProjection = baseProjection }
                let activeProj = frozenProjection ?? baseProjection
                let monRect = activeProj.viewRect(sourceMonitor.rect)
                let rawFrac: Double
                if edge.isHorizontal {
                    rawFrac = Double((value.location.x - monRect.minX) / max(1, monRect.width))
                } else {
                    rawFrac = Double((value.location.y - monRect.minY) / max(1, monRect.height))
                }
                var r = drafts[idx]
                switch end {
                case .start:
                    let next = ArrangementLayout.clampStart(rawFrac, end: r.end)
                    guard abs(next - r.start) > 1e-6 else { return }
                    r.start = next
                case .end:
                    let next = ArrangementLayout.clampEnd(rawFrac, start: r.start)
                    guard abs(next - r.end) > 1e-6 else { return }
                    r.end = next
                }
                drafts[idx] = r
                onMutate()
            }
            .onEnded { _ in
                frozenProjection = nil
            }
    }

    // MARK: Tile Views

    private func localDisplayTile(_ mon: MonitorInfo, rect: CGRect) -> some View {
        let showDimensions = rect.width >= 115 && rect.height >= 44
        let showScale = rect.width >= 152 && rect.height >= 50
        let tileShape = RoundedRectangle(cornerRadius: 7, style: .continuous)

        return ZStack {
            tileShape
                .fill(colorScheme == .dark ? Color(white: 0.22) : Color(nsColor: .windowBackgroundColor))
                .overlay(
                    tileShape.fill(
                        LinearGradient(
                            colors: [
                                colorScheme == .dark ? Color.white.opacity(0.06) : Color.primary.opacity(0.03),
                                Color.clear
                            ],
                            startPoint: .top,
                            endPoint: .bottom
                        )
                    )
                )
                .overlay(alignment: .top) {
                    if mon.primary {
                        Rectangle()
                            .fill(colorScheme == .dark ? Color.white.opacity(0.28) : Color.black.opacity(0.16))
                            .frame(height: 3.5)
                    }
                }
                .clipShape(tileShape)
                .shadow(color: .black.opacity(colorScheme == .dark ? 0.35 : 0.10), radius: colorScheme == .dark ? 4 : 2.5, y: 1.5)
                .overlay(
                    tileShape.strokeBorder(
                        colorScheme == .dark
                            ? (mon.primary ? Color.white.opacity(0.24) : Color.white.opacity(0.14))
                            : (mon.primary ? Color.primary.opacity(0.32) : Color.primary.opacity(0.18)),
                        lineWidth: 1
                    )
                )

            VStack(spacing: 2) {
                Text(mon.name)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.primary)
                    .multilineTextAlignment(.center)
                    .lineLimit(rect.width < 115 && rect.height >= 58 ? 2 : 1)
                    .minimumScaleFactor(0.75)
                    .allowsTightening(true)

                if showDimensions {
                    Text(compactResolution(mon, includeScale: showScale))
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .monospacedDigit()
                        .lineLimit(1)
                        .minimumScaleFactor(0.8)
                        .allowsTightening(true)
                }
            }
            .padding(.horizontal, 6)
            .padding(.top, mon.primary ? 6 : 4)
            .padding(.bottom, 4)
        }
        .frame(width: max(28, rect.width), height: max(22, rect.height))
        .position(x: rect.midX, y: rect.midY)
        .help("\(mon.name) — \(compactResolution(mon, includeScale: true))\(mon.primary ? " (Main)" : "")")
    }

    private func peerDisplayTile(
        rule: SeamRuleInfo,
        peer: PeerInfo?,
        rect: CGRect,
        selected: Bool,
        dragging: Bool,
        isLegacyFallback: Bool,
        isAvailable: Bool
    ) -> some View {
        let tileShape = RoundedRectangle(cornerRadius: 7, style: .continuous)
        let connected = peer?.connected == true
        let resolvedRemote = ArrangementLayout.resolveRemoteMonitor(rule.peerMonitor, in: peer)
        let dotColor: Color = if isAvailable {
            .green
        } else if connected {
            .orange
        } else {
            .secondary.opacity(0.6)
        }

        let showSecondaryLine = rect.height >= 40 && rect.width >= 74
        let secondaryText: String? = {
            if !connected { return "Offline" }
            if let resolvedRemote {
                let name = conciseRemoteMonitorName(resolvedRemote)
                if rect.width >= 155 {
                    return "\(name) · \(compactResolution(resolvedRemote))"
                }
                return name
            }
            if ArrangementLayout.canonicalRemoteMonitor(rule.peerMonitor) != nil {
                return "Disconnected"
            }
            if let monitors = peer?.monitors, !monitors.isEmpty {
                let real = monitors.filter { !ArrangementLayout.isSyntheticMonitorId($0.id) }
                let list = real.isEmpty ? monitors : real
                if list.count == 1, let single = list.first {
                    return rect.width >= 115
                        ? compactResolution(single)
                        : conciseRemoteMonitorName(single)
                }
                return "\(list.count) displays"
            }
            return isLegacyFallback ? "Whole edge" : "Connected"
        }()

        let accentTintOpacity: Double = if dragging {
            0.18
        } else if selected {
            0.14
        } else {
            0.06
        }

        let helpText: String = {
            var parts = [rule.peer]
            if !connected {
                parts.append("Offline")
            } else if let resolvedRemote {
                parts.append("\(conciseRemoteMonitorName(resolvedRemote)) (\(compactResolution(resolvedRemote, includeScale: true)))")
            } else if let pm = ArrangementLayout.canonicalRemoteMonitor(rule.peerMonitor) {
                parts.append("\(rule.peerMonitorName ?? pm) (disconnected)")
            }
            return "\(parts.joined(separator: " — ")). Drag to snap to any Mac display edge."
        }()

        let peerBaseColor: Color = if colorScheme == .dark {
            isAvailable
                ? Color(white: 0.18)
                : Color(white: 0.16).opacity(dragging ? 0.96 : 0.90)
        } else {
            isAvailable
                ? Color(nsColor: .controlBackgroundColor)
                : Color(nsColor: .controlBackgroundColor).opacity(dragging ? 0.95 : 0.85)
        }

        let darkAccentBoost: Double = colorScheme == .dark ? 1.45 : 1.0

        return ZStack {
            tileShape
                .fill(peerBaseColor)
                .overlay {
                    if isAvailable {
                        tileShape.fill(Color.accentColor.opacity(min(0.32, accentTintOpacity * darkAccentBoost)))
                    }
                }
                .clipShape(tileShape)
                .shadow(
                    color: selected && isAvailable
                        ? Color.accentColor.opacity(colorScheme == .dark ? 0.28 : 0.18)
                        : .black.opacity(colorScheme == .dark ? 0.32 : (dragging ? 0.14 : 0.08)),
                    radius: selected || dragging ? 5 : 2,
                    y: dragging ? 2 : 1.5
                )
                .overlay {
                    if isAvailable {
                        tileShape.strokeBorder(
                            selected || dragging ? Color.accentColor : Color.accentColor.opacity(0.55),
                            lineWidth: selected || dragging ? 2 : 1.25
                        )
                    } else {
                        tileShape.strokeBorder(
                            colorScheme == .dark
                                ? (selected || dragging ? Color.white.opacity(0.45) : Color.white.opacity(0.24))
                                : (selected || dragging ? Color.secondary.opacity(0.85) : Color.secondary.opacity(0.48)),
                            style: StrokeStyle(lineWidth: selected || dragging ? 1.75 : 1.25, dash: [4, 3])
                        )
                    }
                }

            VStack(spacing: 2) {
                HStack(spacing: 4) {
                    Circle()
                        .fill(dotColor)
                        .frame(width: 6, height: 6)
                        .accessibilityHidden(true)
                    Text(rule.peer)
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(isAvailable ? .primary : .secondary)
                        .lineLimit(1)
                        .minimumScaleFactor(0.75)
                        .allowsTightening(true)
                }

                if showSecondaryLine, let secondaryText {
                    if !connected {
                        Text(secondaryText)
                            .font(.system(size: 9.5, weight: .medium))
                            .foregroundStyle(.secondary)
                            .padding(.horizontal, 5)
                            .padding(.vertical, 1)
                            .background(Capsule().fill(Color.secondary.opacity(0.14)))
                            .lineLimit(1)
                    } else {
                        Text(secondaryText)
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .minimumScaleFactor(0.75)
                            .allowsTightening(true)
                    }
                }
            }
            .padding(.horizontal, 6)
            .padding(.vertical, 4)
        }
        .frame(width: max(28, rect.width), height: max(22, rect.height))
        .position(x: rect.midX, y: rect.midY)
        .help(helpText)
    }

    @ViewBuilder
    private func seamSegmentStrip(
        monRect: CGRect,
        edge: SeamEdge,
        start: Double,
        end: Double,
        highlighted: Bool,
        available: Bool
    ) -> some View {
        let thickness: CGFloat = highlighted ? 4.0 : 3.0
        let midOffset = Self.channelGap / 2.0
        let color: Color = if available {
            highlighted ? Color.accentColor : Color.accentColor.opacity(0.68)
        } else {
            highlighted ? Color.secondary.opacity(0.75) : Color.secondary.opacity(0.42)
        }

        let barRect: CGRect = {
            switch edge {
            case .bottom:
                let x0 = monRect.minX + CGFloat(start) * monRect.width
                let w = max(6, CGFloat(end - start) * monRect.width)
                return CGRect(x: x0, y: monRect.maxY + midOffset - thickness / 2, width: w, height: thickness)
            case .top:
                let x0 = monRect.minX + CGFloat(start) * monRect.width
                let w = max(6, CGFloat(end - start) * monRect.width)
                return CGRect(x: x0, y: monRect.minY - midOffset - thickness / 2, width: w, height: thickness)
            case .right:
                let y0 = monRect.minY + CGFloat(start) * monRect.height
                let h = max(6, CGFloat(end - start) * monRect.height)
                return CGRect(x: monRect.maxX + midOffset - thickness / 2, y: y0, width: thickness, height: h)
            case .left:
                let y0 = monRect.minY + CGFloat(start) * monRect.height
                let h = max(6, CGFloat(end - start) * monRect.height)
                return CGRect(x: monRect.minX - midOffset - thickness / 2, y: y0, width: thickness, height: h)
            }
        }()

        Capsule()
            .fill(color)
            .shadow(color: highlighted && available ? Color.accentColor.opacity(0.35) : .clear, radius: 2)
            .frame(width: barRect.width, height: barRect.height)
            .position(x: barRect.midX, y: barRect.midY)
    }

    private func segmentHandle(
        monRect: CGRect,
        edge: SeamEdge,
        frac: Double,
        axisOffset: CGFloat,
        available: Bool,
        label: String
    ) -> some View {
        let midOffset = Self.channelGap / 2.0
        let pt: CGPoint = switch edge {
        case .bottom:
            CGPoint(x: monRect.minX + CGFloat(frac) * monRect.width + axisOffset, y: monRect.maxY + midOffset)
        case .top:
            CGPoint(x: monRect.minX + CGFloat(frac) * monRect.width + axisOffset, y: monRect.minY - midOffset)
        case .right:
            CGPoint(x: monRect.maxX + midOffset, y: monRect.minY + CGFloat(frac) * monRect.height + axisOffset)
        case .left:
            CGPoint(x: monRect.minX - midOffset, y: monRect.minY + CGFloat(frac) * monRect.height + axisOffset)
        }
        let ringColor = available ? Color.accentColor : Color.secondary

        return ZStack {
            Color.clear
                .frame(width: 22, height: 22)
                .contentShape(Circle())
            Circle()
                .fill(Color.white)
                .overlay(Circle().strokeBorder(ringColor, lineWidth: 2))
                .shadow(color: .black.opacity(0.22), radius: 1.5, y: 1)
                .frame(width: 10.5, height: 10.5)
        }
        .position(pt)
        .accessibilityLabel(label)
    }

    // MARK: Geometry Helpers

    private func channelOffset(for edge: SeamEdge, distance: CGFloat) -> CGSize {
        switch edge {
        case .left: CGSize(width: -distance, height: 0)
        case .right: CGSize(width: distance, height: 0)
        case .top: CGSize(width: 0, height: -distance)
        case .bottom: CGSize(width: 0, height: distance)
        }
    }

    private func isRouteAvailable(rule: SeamRuleInfo, peer: PeerInfo?) -> Bool {
        guard peer?.connected == true else { return false }
        return ArrangementLayout.isRemoteMonitorOnline(rule.peerMonitor, in: peer)
    }

    private func makeProjection(viewport: CGSize) -> ArrangementProjection {
        var rects: [DisplayRect] = localDisplays.map(\.rect)
        for item in attachedRules {
            rects.append(
                ArrangementLayout.peerTileRect(
                    for: item.rule,
                    localDisplays: localDisplays,
                    peers: peers
                )
            )
        }
        if let snap = liveSnap {
            rects.append(snap.tileRect)
        }
        return ArrangementLayout.makeProjection(
            rects: rects,
            viewportWidth: Double(viewport.width),
            viewportHeight: Double(viewport.height),
            padding: 18,
            worldPaddingXFraction: 0.06,
            worldPaddingYFraction: 0.08,
            minWorldPadding: 100
        )
    }
}

// MARK: Wrapping Flow Layout (macOS 14+)

private struct FlowLayout: Layout {
    var horizontalSpacing: CGFloat = 6
    var verticalSpacing: CGFloat = 6

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let maxWidth = proposal.width ?? .infinity
        var currentX: CGFloat = 0
        var currentY: CGFloat = 0
        var rowHeight: CGFloat = 0
        var totalWidth: CGFloat = 0

        for subview in subviews {
            let size = subview.sizeThatFits(.unspecified)
            if currentX > 0 && currentX + size.width > maxWidth {
                currentX = 0
                currentY += rowHeight + verticalSpacing
                rowHeight = 0
            }
            totalWidth = max(totalWidth, currentX + size.width)
            currentX += size.width + horizontalSpacing
            rowHeight = max(rowHeight, size.height)
        }
        return CGSize(width: min(totalWidth, maxWidth), height: currentY + rowHeight)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        var currentX = bounds.minX
        var currentY = bounds.minY
        var rowHeight: CGFloat = 0

        for subview in subviews {
            let size = subview.sizeThatFits(.unspecified)
            if currentX > bounds.minX && currentX + size.width > bounds.maxX {
                currentX = bounds.minX
                currentY += rowHeight + verticalSpacing
                rowHeight = 0
            }
            subview.place(
                at: CGPoint(x: currentX, y: currentY),
                anchor: .topLeading,
                proposal: ProposedViewSize(size)
            )
            currentX += size.width + horizontalSpacing
            rowHeight = max(rowHeight, size.height)
        }
    }
}

// MARK: Dual-Thumb Smooth Range Slider Bar

private struct RangeSliderBar: View {
    @Binding var start: Double
    @Binding var end: Double
    var minSpan: Double = ArrangementLayout.minSpan
    var disabled: Bool = false
    var onChange: () -> Void

    @State private var activeThumb: Thumb?
    @State private var spanDragOrigin: (start: Double, end: Double)?
    @FocusState private var focusedThumb: FocusThumb?

    private enum Thumb { case start, end, span }
    private enum FocusThumb: Hashable { case start, end }
    private static let trackCoordSpace = "range-bar-track"
    private let thumbDiameter: CGFloat = 14
    private let hitSize: CGFloat = 24

    var body: some View {
        HStack(spacing: 6) {
            endpointBadge(for: .start, value: start)

            GeometryReader { geo in
                let radius = thumbDiameter / 2
                let usableWidth = max(1, geo.size.width - thumbDiameter)
                let startX = radius + CGFloat(start) * usableWidth
                let endX = radius + CGFloat(end) * usableWidth
                let spanWidth = max(4, endX - startX)
                let midY = geo.size.height / 2

                ZStack(alignment: .leading) {
                    // Base track
                    Capsule()
                        .fill(Color.primary.opacity(0.12))
                        .frame(width: usableWidth, height: 5)
                        .position(x: radius + usableWidth / 2, y: midY)

                    // Highlighted active span
                    Capsule()
                        .fill(disabled ? Color.secondary.opacity(0.45) : Color.accentColor)
                        .frame(width: spanWidth, height: 5)
                        .position(x: startX + spanWidth / 2, y: midY)
                        .allowsHitTesting(false)

                    // Draggable interior span hit region (sits below thumbs in Z-order)
                    if spanWidth > thumbDiameter {
                        Color.clear
                            .frame(width: spanWidth - thumbDiameter, height: hitSize)
                            .contentShape(Rectangle())
                            .position(x: startX + spanWidth / 2, y: midY)
                            .gesture(
                                DragGesture(minimumDistance: 2, coordinateSpace: .named(Self.trackCoordSpace))
                                    .onChanged { value in
                                        guard !disabled else { return }
                                        if spanDragOrigin == nil {
                                            activeThumb = .span
                                            spanDragOrigin = (start, end)
                                        }
                                        guard let origin = spanDragOrigin else { return }
                                        let width = origin.end - origin.start
                                        let delta = Double(value.translation.width / usableWidth)
                                        let clampedStart = max(0.0, min(1.0 - width, origin.start + delta))
                                        let roundedStart = (clampedStart * 100.0).rounded() / 100.0
                                        let boundedStart = max(0.0, min(1.0 - width, roundedStart))
                                        let boundedEnd = min(1.0, ((boundedStart + width) * 100.0).rounded() / 100.0)
                                        guard boundedEnd - boundedStart >= minSpan - 1e-6 else { return }
                                        if abs(boundedStart - start) > 1e-6 || abs(boundedEnd - end) > 1e-6 {
                                            start = boundedStart
                                            end = boundedEnd
                                            onChange()
                                        }
                                    }
                                    .onEnded { _ in
                                        activeThumb = nil
                                        spanDragOrigin = nil
                                    }
                            )
                    }

                    // Start thumb
                    thumbView(isActive: activeThumb == .start || (focusedThumb == .start && !disabled))
                        .position(x: startX, y: midY)
                        .gesture(
                            DragGesture(minimumDistance: 0, coordinateSpace: .named(Self.trackCoordSpace))
                                .onChanged { value in
                                    guard !disabled else { return }
                                    activeThumb = .start
                                    focusedThumb = .start
                                    let raw = Double((value.location.x - radius) / usableWidth)
                                    let next = ArrangementLayout.clampStart(raw, end: end, minSpan: minSpan)
                                    if abs(next - start) > 1e-6 {
                                        start = next
                                        onChange()
                                    }
                                }
                                .onEnded { _ in activeThumb = nil }
                        )
                        .accessibilityLabel("Segment start")
                        .accessibilityValue("\(Int((start * 100).rounded())) percent")
                        .accessibilityAdjustableAction { direction in
                            nudge(.start, by: direction == .increment ? 0.01 : -0.01)
                        }

                    // End thumb
                    thumbView(isActive: activeThumb == .end || (focusedThumb == .end && !disabled))
                        .position(x: endX, y: midY)
                        .gesture(
                            DragGesture(minimumDistance: 0, coordinateSpace: .named(Self.trackCoordSpace))
                                .onChanged { value in
                                    guard !disabled else { return }
                                    activeThumb = .end
                                    focusedThumb = .end
                                    let raw = Double((value.location.x - radius) / usableWidth)
                                    let next = ArrangementLayout.clampEnd(raw, start: start, minSpan: minSpan)
                                    if abs(next - end) > 1e-6 {
                                        end = next
                                        onChange()
                                    }
                                }
                                .onEnded { _ in activeThumb = nil }
                        )
                        .accessibilityLabel("Segment end")
                        .accessibilityValue("\(Int((end * 100).rounded())) percent")
                        .accessibilityAdjustableAction { direction in
                            nudge(.end, by: direction == .increment ? 0.01 : -0.01)
                        }
                }
                .coordinateSpace(name: Self.trackCoordSpace)
            }
            .frame(height: hitSize)

            endpointBadge(for: .end, value: end)
        }
        .opacity(disabled ? 0.6 : 1)
        .onChange(of: disabled) { _, isDisabled in
            if isDisabled {
                focusedThumb = nil
            }
        }
    }

    private func endpointBadge(for thumb: FocusThumb, value: Double) -> some View {
        let isFocused = focusedThumb == thumb && !disabled
        let label = thumb == .start ? "Segment start" : "Segment end"
        let pct = Int((value * 100).rounded())
        return Text("\(pct)%")
            .font(.caption.weight(.medium))
            .foregroundStyle(isFocused ? Color.accentColor : .secondary)
            .monospacedDigit()
            .lineLimit(1)
            .frame(width: 38, height: 20, alignment: .center)
            .background(
                RoundedRectangle(cornerRadius: 5, style: .continuous)
                    .fill(isFocused ? Color.accentColor.opacity(0.12) : Color.primary.opacity(0.04))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 5, style: .continuous)
                    .strokeBorder(
                        isFocused ? Color.accentColor : Color.primary.opacity(0.10),
                        lineWidth: isFocused ? 1.5 : 0.75
                    )
            )
            .contentShape(RoundedRectangle(cornerRadius: 5, style: .continuous))
            .focusable(!disabled)
            .focusEffectDisabled()
            .focused($focusedThumb, equals: thumb)
            .onTapGesture {
                guard !disabled else { return }
                focusedThumb = thumb
            }
            .onKeyPress { press in
                guard !disabled else { return .ignored }
                let step = press.modifiers.contains(.shift) ? 0.05 : 0.01
                switch press.key {
                case .leftArrow, .downArrow:
                    nudge(thumb, by: -step)
                    return .handled
                case .rightArrow, .upArrow:
                    nudge(thumb, by: step)
                    return .handled
                default:
                    return .ignored
                }
            }
            .help("\(label): click or tab to focus, use arrow keys to nudge by 1% (Shift+arrow for 5%)")
            .accessibilityLabel(label)
            .accessibilityValue("\(pct) percent")
            .accessibilityAdjustableAction { direction in
                nudge(thumb, by: direction == .increment ? 0.01 : -0.01)
            }
    }

    private func nudge(_ thumb: FocusThumb, by delta: Double) {
        guard !disabled else { return }
        switch thumb {
        case .start:
            let next = ArrangementLayout.clampStart(start + delta, end: end, minSpan: minSpan)
            if abs(next - start) > 1e-6 {
                start = next
                onChange()
            }
        case .end:
            let next = ArrangementLayout.clampEnd(end + delta, start: start, minSpan: minSpan)
            if abs(next - end) > 1e-6 {
                end = next
                onChange()
            }
        }
    }

    private func thumbView(isActive: Bool) -> some View {
        ZStack {
            Color.clear
                .frame(width: hitSize, height: hitSize)
                .contentShape(Circle())
            Circle()
                .fill(Color.white)
                .overlay(
                    Circle().strokeBorder(
                        isActive ? Color.accentColor : Color.primary.opacity(0.22),
                        lineWidth: isActive ? 2 : 1
                    )
                )
                .shadow(color: .black.opacity(isActive ? 0.24 : 0.16), radius: isActive ? 2.5 : 1.5, y: 1)
                .frame(width: thumbDiameter, height: thumbDiameter)
        }
    }
}

// MARK: Granular Seam Inspector

private struct SeamInspector: View {
    @Environment(\.colorScheme) private var colorScheme
    let index: Int
    @Binding var rule: SeamRuleInfo
    let localDisplays: [MonitorInfo]
    let peers: [PeerInfo]
    @Binding var showDestinationSpan: Bool
    let canPromotePeer: Bool
    let isDraft: Bool
    let disabled: Bool
    let onPromotePeer: () -> Void
    let onRemove: () -> Void
    let onMutate: () -> Void

    private var resolvedLocal: MonitorInfo? {
        ArrangementLayout.resolveLocalMonitor(rule.monitor, in: localDisplays)
    }

    private var selectedPeer: PeerInfo? {
        peers.first(where: { $0.name == rule.peer })
    }

    private var hasCustomReturnSpan: Bool {
        rule.peerStart > 0.001 || rule.peerEnd < 0.999
    }

    private var statusBadge: (text: String, color: Color) {
        if resolvedLocal == nil {
            return ("Mac display disconnected", .orange)
        }
        guard let selectedPeer else {
            return ("Peer missing", .red)
        }
        if !selectedPeer.connected {
            return ("Peer offline", .secondary)
        }
        if !ArrangementLayout.isRemoteMonitorOnline(rule.peerMonitor, in: selectedPeer) {
            return ("Peer display disconnected", .orange)
        }
        if isDraft { return ("Unsaved", .orange) }
        return (rule.status.label, rule.active ? .green : .secondary)
    }

    private var segmentReadout: String {
        let startPct = Int((rule.start * 100).rounded())
        let endPct = Int((rule.end * 100).rounded())
        let pct = "\(startPct)%\u{2013}\(endPct)%"
        guard let mon = resolvedLocal else { return pct }
        let total = rule.edge.isHorizontal ? mon.width : mon.height
        let px0 = Int((rule.start * total).rounded())
        let px1 = Int((rule.end * total).rounded())
        let span = max(1, px1 - px0)
        let dimensionWord = rule.edge.isHorizontal ? "wide" : "tall"
        return "\(pct) · \(px0)\u{2013}\(px1) pt (\(span) pt \(dimensionWord))"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            // Inspector header
            HStack(spacing: 8) {
                Circle()
                    .fill(statusBadge.color)
                    .frame(width: 7, height: 7)
                    .accessibilityHidden(true)
                Text("Seam \(index + 1)")
                    .font(.subheadline.weight(.semibold))
                Text(statusBadge.text)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(statusBadge.color == .secondary ? .secondary : statusBadge.color)
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2)
                    .background(
                        Capsule().fill(
                            statusBadge.color == .secondary
                                ? Color.secondary.opacity(0.12)
                                : statusBadge.color.opacity(0.12)
                        )
                    )
                Spacer(minLength: 8)
                if canPromotePeer {
                    Button("Make Primary", action: onPromotePeer)
                        .controlSize(.small)
                        .disabled(disabled)
                        .help("Move \(rule.peer) seams to the top so Seam prioritizes this peer")
                }
                Button(role: .destructive, action: onRemove) {
                    Label("Remove", systemImage: "trash")
                }
                .controlSize(.small)
                .disabled(disabled)
                .help("Remove this seam")
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 8)

            Divider()

            // Aligned form grid
            Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 8) {
                GridRow {
                    Text("Mac display")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .gridColumnAlignment(.trailing)
                    Picker("Mac display", selection: Binding(
                        get: { rule.monitor },
                        set: { newId in
                            guard newId != rule.monitor else { return }
                            rule.monitor = newId
                            rule.monitorName = localDisplays.first(where: { $0.id == newId })?.name
                            onMutate()
                        }
                    )) {
                        ForEach(localDisplays) { mon in
                            Text("\(mon.name) (\(compactResolution(mon, includeScale: true)))\(mon.primary ? " — Main" : "")")
                                .tag(mon.id)
                        }
                        Text("Main display (auto)").tag("main")
                        if rule.monitor != "main" && !localDisplays.contains(where: { $0.id == rule.monitor }) {
                            Text("\(rule.monitorName ?? rule.monitor) (disconnected)").tag(rule.monitor)
                        }
                    }
                    .labelsHidden()
                    .disabled(disabled)
                }

                GridRow {
                    Text("Mac edge")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                    Picker("Mac edge", selection: Binding(
                        get: { rule.edge },
                        set: { newEdge in
                            guard newEdge != rule.edge else { return }
                            let nextPeerEdge = ArrangementLayout.resolvedPeerEdge(
                                previousEdge: rule.edge,
                                previousPeerEdge: rule.peerEdge,
                                newEdge: newEdge
                            )
                            rule.edge = newEdge
                            rule.peerEdge = nextPeerEdge
                            onMutate()
                        }
                    )) {
                        ForEach(SeamEdge.allCases) { e in
                            Text(e.label).tag(e)
                        }
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .disabled(disabled)
                }

                GridRow {
                    Text("Segment")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .padding(.top, 4)
                        .gridCellAnchor(.topTrailing)
                    VStack(alignment: .leading, spacing: 5) {
                        RangeSliderBar(
                            start: $rule.start,
                            end: $rule.end,
                            disabled: disabled,
                            onChange: onMutate
                        )

                        let currentPreset = activePreset
                        FlowLayout(horizontalSpacing: 5, verticalSpacing: 5) {
                            presetPill("Full", active: currentPreset == .full) { setSpan(0.0, 1.0) }
                            presetPill("Center 50%", active: currentPreset == .centerHalf) { setSpan(0.25, 0.75) }
                            presetPill("Match Peer", active: currentPreset == .matchPeer) {
                                if let mon = resolvedLocal {
                                    let (s, e) = ArrangementLayout.matchPeerSegment(
                                        source: mon,
                                        edge: rule.edge,
                                        peer: selectedPeer,
                                        peerMonitorId: rule.peerMonitor
                                    )
                                    setSpan(s, e)
                                } else {
                                    setSpan(0.25, 0.75)
                                }
                            }
                            presetPill(rule.edge.isHorizontal ? "Left Half" : "Top Half", active: currentPreset == .firstHalf) {
                                setSpan(0.0, 0.5)
                            }
                            presetPill(rule.edge.isHorizontal ? "Right Half" : "Bottom Half", active: currentPreset == .secondHalf) {
                                setSpan(0.5, 1.0)
                            }
                        }

                        Text(segmentReadout)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .monospacedDigit()
                    }
                }

                GridRow {
                    Text("Destination")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                    HStack(spacing: 8) {
                        Picker("Peer", selection: Binding(
                            get: { rule.peer },
                            set: { newPeer in
                                guard newPeer != rule.peer else { return }
                                rule.peer = newPeer
                                rule.peerMonitor = nil
                                rule.peerMonitorName = nil
                                onMutate()
                            }
                        )) {
                            ForEach(peers) { p in
                                Text(p.name).tag(p.name)
                            }
                            if !peers.contains(where: { $0.name == rule.peer }) {
                                Text("\(rule.peer) (missing)").tag(rule.peer)
                            }
                        }
                        .labelsHidden()
                        .frame(minWidth: 112, idealWidth: 126, maxWidth: 150)
                        .disabled(disabled)

                        remoteMonitorPicker
                    }
                }

                GridRow {
                    Text("Return edge")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                    HStack(spacing: 10) {
                        Picker("Return edge", selection: Binding(
                            get: { rule.peerEdge },
                            set: { newEdge in
                                guard newEdge != rule.peerEdge else { return }
                                rule.peerEdge = newEdge
                                onMutate()
                            }
                        )) {
                            ForEach(SeamEdge.allCases) { e in
                                Text(e == rule.edge.opposite ? "\(e.label) (opposite)" : e.label).tag(e)
                            }
                        }
                        .labelsHidden()
                        .frame(width: 156)
                        .disabled(disabled)

                        Spacer(minLength: 4)

                        Button {
                            withAnimation(.easeInOut(duration: 0.15)) {
                                showDestinationSpan.toggle()
                            }
                        } label: {
                            HStack(spacing: 4) {
                                if !showDestinationSpan && hasCustomReturnSpan {
                                    Text("Return span (\(Int((rule.peerStart * 100).rounded()))%\u{2013}\(Int((rule.peerEnd * 100).rounded()))%)")
                                } else {
                                    Text(showDestinationSpan ? "Hide return span" : "Return span")
                                }
                                Image(systemName: showDestinationSpan ? "chevron.up" : "chevron.down")
                                    .font(.caption2.weight(.semibold))
                            }
                        }
                        .buttonStyle(.link)
                        .font(.callout)
                    }
                }

                if showDestinationSpan {
                    GridRow {
                        Text("Return span")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            .padding(.top, 4)
                            .gridCellAnchor(.topTrailing)
                        VStack(alignment: .leading, spacing: 6) {
                            RangeSliderBar(
                                start: $rule.peerStart,
                                end: $rule.peerEnd,
                                disabled: disabled,
                                onChange: onMutate
                            )
                            if hasCustomReturnSpan {
                                HStack {
                                    Text("Maps return movement along \(Int((rule.peerStart * 100).rounded()))%\u{2013}\(Int((rule.peerEnd * 100).rounded()))% of the peer edge.")
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                    Spacer(minLength: 8)
                                    Button("Reset") {
                                        rule.peerStart = 0.0
                                        rule.peerEnd = 1.0
                                        onMutate()
                                    }
                                    .buttonStyle(.link)
                                    .font(.caption)
                                    .disabled(disabled)
                                }
                            }
                        }
                    }
                }
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 11)
        }
        .background(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .fill(colorScheme == .dark ? Color.white.opacity(0.055) : Color(nsColor: .controlBackgroundColor))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .strokeBorder(
                    colorScheme == .dark ? Color.white.opacity(0.10) : Color(nsColor: .separatorColor).opacity(0.55),
                    lineWidth: 1
                )
        )
    }

    private var remoteMonitorPicker: some View {
        let realRemote = (selectedPeer?.monitors ?? []).filter { !ArrangementLayout.isSyntheticMonitorId($0.id) }
        let resolvedSelection = ArrangementLayout.canonicalRemoteMonitor(rule.peerMonitor, in: selectedPeer) ?? ""

        return Picker("Peer display", selection: Binding(
            get: { resolvedSelection },
            set: { val in
                guard val != resolvedSelection else { return }
                if val.isEmpty {
                    rule.peerMonitor = nil
                    rule.peerMonitorName = nil
                } else {
                    rule.peerMonitor = val
                    rule.peerMonitorName = realRemote.first(where: { $0.id == val })?.name
                }
                onMutate()
            }
        )) {
            Text("All displays").tag("")
            ForEach(realRemote) { m in
                Text(ArrangementLayout.formatRemoteMonitorLabel(m)).tag(m.id)
            }
            if !resolvedSelection.isEmpty && !realRemote.contains(where: { $0.id == resolvedSelection }) {
                if resolvedSelection == "main" {
                    Text("Primary display").tag("main")
                } else if selectedPeer?.connected == true {
                    Text("\(rule.peerMonitorName ?? resolvedSelection) (disconnected)").tag(resolvedSelection)
                } else {
                    Text(rule.peerMonitorName ?? resolvedSelection).tag(resolvedSelection)
                }
            }
        }
        .labelsHidden()
        .disabled(disabled)
    }

    private func presetPill(_ title: String, active: Bool, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Text(title)
                .font(.caption)
                .foregroundStyle(active ? Color.accentColor : .primary)
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .background(
                    Capsule().fill(active ? Color.accentColor.opacity(0.14) : Color.primary.opacity(0.06))
                )
                .overlay(
                    Capsule().strokeBorder(
                        active ? Color.accentColor.opacity(0.55) : Color(nsColor: .separatorColor).opacity(0.45),
                        lineWidth: 1
                    )
                )
        }
        .buttonStyle(.plain)
        .disabled(disabled)
    }

    private enum SegmentPreset {
        case full, centerHalf, firstHalf, secondHalf, matchPeer
    }

    private var activePreset: SegmentPreset? {
        if matchesSpan(0.0, 1.0) { return .full }
        if matchesSpan(0.25, 0.75) { return .centerHalf }
        if matchesSpan(0.0, 0.5) { return .firstHalf }
        if matchesSpan(0.5, 1.0) { return .secondHalf }
        if matchesPeerSpan { return .matchPeer }
        return nil
    }

    private func matchesSpan(_ s: Double, _ e: Double) -> Bool {
        abs(rule.start - s) < 0.005 && abs(rule.end - e) < 0.005
    }

    private var matchesPeerSpan: Bool {
        guard let mon = resolvedLocal else { return false }
        let (s, e) = ArrangementLayout.matchPeerSegment(
            source: mon,
            edge: rule.edge,
            peer: selectedPeer,
            peerMonitorId: rule.peerMonitor
        )
        return matchesSpan(s, e)
    }

    private func setSpan(_ s: Double, _ e: Double) {
        let (ns, ne) = ArrangementLayout.normalizeSegment(start: s, end: e)
        guard abs(ns - rule.start) > 1e-6 || abs(ne - rule.end) > 1e-6 else { return }
        rule.start = ns
        rule.end = ne
        onMutate()
    }
}
