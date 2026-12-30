import SwiftUI

struct FileSelectionSheet: View {
    let vm: TorrentVM
    let files: [FileInfo]
    let freeBytes: Int64?
    let onConfirm: ([UInt32]) -> Void
    let onCancel: () -> Void

    @State private var selectedIndexes: Set<UInt32>

    init(vm: TorrentVM, files: [FileInfo], freeBytes: Int64?, onConfirm: @escaping ([UInt32]) -> Void, onCancel: @escaping () -> Void) {
        self.vm = vm
        self.files = files
        self.freeBytes = freeBytes
        self.onConfirm = onConfirm
        self.onCancel = onCancel
        // Files already complete on disk start ticked even if they were unticked earlier:
        // otherwise a finished episode looks like one the app has lost track of.
        _selectedIndexes = State(initialValue: Set(files.filter {
            $0.selected || ($0.sizeBytes > 0 && $0.downloadedBytes >= $0.sizeBytes)
        }.map(\.index)))
    }

    // Bytes still to fetch for the current selection (already-downloaded data excluded).
    private var bytesToDownload: UInt64 {
        files.filter { selectedIndexes.contains($0.index) }
            .reduce(0) { $0 + ($1.sizeBytes - min($1.sizeBytes, $1.downloadedBytes)) }
    }

    private var notEnoughSpace: Bool {
        guard let freeBytes else { return false }
        return bytesToDownload > UInt64(max(0, freeBytes))
    }

    private var summaryText: String {
        let size = Formatters.bytes.string(fromByteCount: Int64(clamping: bytesToDownload))
        return "\(selectedIndexes.count) of \(files.count) files · \(size) to download"
    }

    @ViewBuilder
    private func downloadedBadge(_ file: FileInfo) -> some View {
        if file.sizeBytes > 0, file.downloadedBytes >= file.sizeBytes {
            Label("Downloaded", systemImage: "checkmark.circle.fill")
                .font(.caption)
                .foregroundStyle(.green)
        } else if file.downloadedBytes > 0, file.sizeBytes > 0 {
            Text("\(Int(Double(file.downloadedBytes) / Double(file.sizeBytes) * 100))% downloaded")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }

    var body: some View {
        VStack(spacing: 0) {
            Text(vm.info.name.isEmpty ? "(Unknown)" : vm.info.name)
                .font(.headline)
                .padding()

            Divider()

            HStack {
                Button("Select all") {
                    selectedIndexes = Set(files.map(\.index))
                }
                Button("Select none") {
                    selectedIndexes = []
                }
                Spacer()
            }
            .padding(.horizontal)
            .padding(.vertical, 8)

            Divider()

            List(files, id: \.index) { file in
                Toggle(isOn: Binding(
                    get: { selectedIndexes.contains(file.index) },
                    set: { isOn in
                        if isOn {
                            selectedIndexes.insert(file.index)
                        } else {
                            selectedIndexes.remove(file.index)
                        }
                    }
                )) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(file.path)
                            .lineLimit(2)
                        HStack(spacing: 8) {
                            Text(Formatters.bytes.string(fromByteCount: Int64(clamping: file.sizeBytes)))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            downloadedBadge(file)
                        }
                    }
                }
            }

            Divider()

            HStack {
                Text(summaryText)
                Spacer()
                if let freeBytes {
                    Text("\(Formatters.bytes.string(fromByteCount: freeBytes)) free")
                        .foregroundStyle(notEnoughSpace ? .red : .secondary)
                        .help(notEnoughSpace ? "Not enough free space for the selected files" : "")
                }
            }
            .font(.caption)
            .foregroundStyle(.secondary)
            .padding(.horizontal)
            .padding(.vertical, 8)

            Divider()

            HStack {
                Button("Cancel") {
                    onCancel()
                }
                .keyboardShortcut(.cancelAction)

                Spacer()

                Button("Download") {
                    onConfirm(Array(selectedIndexes))
                }
                .keyboardShortcut(.defaultAction)
                .disabled(selectedIndexes.isEmpty)
            }
            .padding()
        }
        .frame(minWidth: 480, minHeight: 320)
    }
}
