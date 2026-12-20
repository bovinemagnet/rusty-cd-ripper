// Run through check-scanner-interop.py, which selects the pinned scanner package.
import 'dart:io';
import 'package:dart_cue/dart_cue.dart';
import 'package:mymediascanner/core/utils/audio_metadata_reader.dart';
import 'package:mymediascanner/domain/entities/rip_album.dart';
import 'package:mymediascanner/domain/entities/rip_track.dart';
import 'package:mymediascanner/domain/repositories/i_rip_library_repository.dart';
import 'package:mymediascanner/domain/usecases/scan_rip_library_usecase.dart';

// Only the persistence boundary is replaced; scanning, metadata and CUE parsing
// execute the upstream implementation. No user's database is opened.
class CaptureRepository implements IRipLibraryRepository {
  final albums = <String, RipAlbum>{};
  final tracks = <String, List<RipTrack>>{};
  @override
  Future<List<RipAlbum>> getAllNonDeleted() async => albums.values.toList();
  @override
  Future<void> insertAlbumWithTracks(RipAlbum a, List<RipTrack> t) async {
    albums[a.id] = a;
    tracks[a.id] = t;
  }
  @override
  Future<void> updateAlbumAndReplaceTracks(RipAlbum a, List<RipTrack> t) =>
      insertAlbumWithTracks(a, t);
  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw StateError('Unexpected repository call: ${invocation.memberName}');
}

void check(bool ok, String detail) {
  if (!ok) throw StateError(detail);
}

Future<void> main(List<String> args) async {
  final root = Directory('${args.single}/archive');
  final repo = CaptureRepository();
  final scanner = ScanRipLibraryUseCase(repository: repo);
  for (final withCue in [true, false]) {
    if (!withCue) {
      await for (final f in root.list(recursive: true)) {
        if (f is File && f.path.endsWith('.cue')) await f.delete();
      }
    }
    // Rescan the same repository to exercise update/replace as well as insert.
    await scanner.execute(root.path).drain<void>();
    check(repo.albums.length == 2, 'Expected one album directory per disc');
    final uniquePaths = <String>{};
    final discs = <int>{};
    for (final a in repo.albums.values) {
      check(a.artist == 'Various Artists', 'Compilation album artist: ${a.artist}');
      check(a.albumTitle == 'Scanner Compilation', 'Album title: ${a.albumTitle}');
      check((a.cueFilePath != null) == withCue, 'CUE association');
      final tracks = repo.tracks[a.id]!;
      check(tracks.length == 2 && a.trackCount == 2, 'Duplicate/missing tracks');
      final numbers = <int>{};
      for (final t in tracks) {
        check(uniquePaths.add(t.filePath), 'Duplicate path ${t.filePath}');
        check(await File(t.filePath).exists(), 'Unresolved audio path');
        final meta = await AudioMetadataReader.readMetadata(t.filePath);
        check(meta != null, 'FLAC metadata could not be read');
        check(t.discNumber == meta!.discNumber, 'CUE/FLAC disc number mismatch');
        discs.add(t.discNumber);
        numbers.add(t.trackNumber);
        check(t.trackNumber == meta.trackNumber, 'Physical track number mismatch');
        check(t.title == meta.title, 'Track title mismatch');
        check(meta.title == (t.trackNumber == 1 ? 'Étoile' : '夜の音'), 'Unicode title');
        check(meta.artist == (t.trackNumber == 1 ? 'Artist One' : 'Artist Two'),
            'Per-track artist');
        check(meta.albumArtist == 'Various Artists', 'ALBUMARTIST tag');
        check(meta.totalTracks == 2, 'TOTALTRACKS tag');
        check(meta.durationMs == 6000, 'Exact FLAC duration: ${meta.durationMs}');
        check(t.endMs == null, 'Per-file track must play to EOF');
        check(t.startMs == (withCue ? 0 : null), 'Per-file INDEX 01');
        if (!withCue) check(t.durationMs == 6000, 'Scanner duration');
      }
      check(numbers.containsAll([1, 2]), 'Physical numbering');
    }
    check(discs.containsAll([1, 2]), 'Disc two was lost');
    check(uniquePaths.length == 4, 'Expected four distinct playable tracks');
    print('PASS: two-disc compilation ${withCue ? "with" : "without"} CUE');
  }

  final images = Directory('${args.single}/images');
  final imageRepo = CaptureRepository();
  final imageScanner = ScanRipLibraryUseCase(repository: imageRepo);
  // Initial import and rescan must retain exactly two playable spans per image.
  for (var scan = 0; scan < 2; scan++) {
    await imageScanner.execute(images.path).drain<void>();
    check(imageRepo.albums.length == 2, 'Expected two image album directories');
    final discs = <int>{};
    for (final a in imageRepo.albums.values) {
      check(a.artist == 'Various Artists' && a.albumTitle == 'Scanner Compilation', 'Image album metadata');
      check(a.cueFilePath != null && a.trackCount == 2, 'Image CUE association');
      final tracks = imageRepo.tracks[a.id]!..sort((a, b) => a.trackNumber.compareTo(b.trackNumber));
      check(tracks.length == 2, 'Image duplicate/missing tracks');
      check(tracks[0].trackNumber == 1 && tracks[1].trackNumber == 2, 'Image physical numbering');
      check(tracks[0].filePath == tracks[1].filePath, 'Both spans must share one image');
      check(tracks[0].startMs == 0 && tracks[0].endMs == 6000, 'First image span');
      check(tracks[1].startMs == 6000 && tracks[1].endMs == null, 'Last image span plays to EOF');
      check(tracks[0].title == 'Étoile' && tracks[1].title == '夜の音', 'Image Unicode titles');
      final meta = await AudioMetadataReader.readMetadata(tracks[0].filePath);
      check(meta != null && meta.durationMs == 12000, 'Image FLAC duration');
      check(meta!.discNumber == tracks[0].discNumber && meta.discNumber == tracks[1].discNumber,
          'Image CUE/FLAC disc metadata');
      check(meta.totalTracks == 2, 'Image TOTALTRACKS');
      discs.add(tracks[0].discNumber);
      final sheet = await parseCueFile('${images.path}/${a.cueFilePath}');
      check(sheet != null && sheet.files.single.tracks.length == 2, 'Actual CUE parser');
      check(sheet!.files.single.tracks[0].performer == 'Artist One' &&
          sheet.files.single.tracks[1].performer == 'Artist Two', 'Image per-track performers');
    }
    check(discs.containsAll([1, 2]), 'Image disc two was lost');
  }
  print('PASS: two-disc single-image FLAC/CUE, exact playable spans and rescan');
}
