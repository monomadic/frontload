import Foundation
import AVFoundation
let src=URL(fileURLWithPath:CommandLine.arguments[1])
let out=URL(fileURLWithPath:CommandLine.arguments[2])
let session=AVAssetExportSession(asset:AVURLAsset(url:src),presetName:AVAssetExportPresetPassthrough)!
try await session.export(to:out,as:.mov)
