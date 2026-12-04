package gotaglib

// Octo's derivation oracle: Navidrome's own extractor, ToMediaFile and ToAlbum over a folder of
// files, written as JSON in the field names of Octo's SongFacts and AlbumFacts. Copied into
// Navidrome's adapters/gotaglib and run as `go test -run '^TestOctoDeriveOracle$'` with
// OCTO_FIXTURES (the files) and OCTO_ORACLE_OUT (the JSON written); never part of Navidrome.

import (
	"context"
	"encoding/json"
	"io/fs"
	"os"
	"path/filepath"
	"slices"
	"sort"
	"testing"
	"time"

	"github.com/navidrome/navidrome/model"
	"github.com/navidrome/navidrome/model/metadata"
	"github.com/navidrome/navidrome/tests"
)

type octoFileInfo struct {
	fs.FileInfo
}

func (octoFileInfo) BirthTime() time.Time { return time.Unix(1_700_000_000, 0).UTC() }
func (octoFileInfo) ModTime() time.Time   { return time.Unix(1_700_000_000, 0).UTC() }

func octoCredits(p model.Participants) []map[string]any {
	roles := make([]string, 0, len(p))
	byName := map[string]model.ParticipantList{}
	for role, list := range p {
		roles = append(roles, role.String())
		byName[role.String()] = list
	}
	sort.Strings(roles)
	out := []map[string]any{}
	for _, role := range roles {
		for _, a := range byName[role] {
			out = append(out, map[string]any{
				"role": role, "sub_role": a.SubRole, "artist_id": a.ID, "name": a.Name,
				"sort_name": a.SortArtistName, "order_name": a.OrderArtistName, "mbz_artist_id": a.MbzArtistID,
			})
		}
	}
	return out
}

func octoTags(t model.Tags) map[string][]string {
	out := map[string][]string{}
	for k, v := range t {
		out[string(k)] = v
	}
	return out
}

func octoGenres(t model.Tags) (string, []string) {
	g, gs := t.ToGenres()
	names := []string{}
	for _, x := range gs {
		names = append(names, x.Name)
	}
	return g, names
}

func TestOctoDeriveOracle(t *testing.T) {
	tests.Init(t, false)
	dir := os.Getenv("OCTO_FIXTURES")
	entries, err := os.ReadDir(dir)
	if err != nil {
		t.Fatal(err)
	}
	ex := extractor{fs: os.DirFS(dir)}
	lib := model.Library{ID: 1}
	ctx := context.Background()
	songs := map[string]any{}
	layers := map[string]any{}
	var mfs model.MediaFiles
	for _, e := range entries {
		name := e.Name()
		if e.IsDir() || filepath.Ext(name) == ".jpg" {
			continue
		}
		info, err := ex.extractMetadata(name)
		if err != nil {
			songs[name] = nil
			continue
		}
		st, _ := os.Stat(filepath.Join(dir, name))
		layers[name] = map[string]any{
			"tags": info.Tags, "duration_ns": int64(info.AudioProperties.Duration),
			"bit_rate": info.AudioProperties.BitRate, "sample_rate": info.AudioProperties.SampleRate,
			"bit_depth": info.AudioProperties.BitDepth, "channels": info.AudioProperties.Channels,
			"codec": info.AudioProperties.Codec, "has_picture": info.HasPicture,
		}
		info.FileInfo = octoFileInfo{st}
		mf := metadata.New(name, *info).ToMediaFile(ctx, lib, "f-"+name)
		genre, genres := octoGenres(mf.Tags)
		songs[name] = map[string]any{
			"title": mf.Title, "album": mf.Album, "artist": mf.Artist, "artist_id": mf.ArtistID,
			"album_artist": mf.AlbumArtist, "album_artist_id": mf.AlbumArtistID, "has_cover_art": mf.HasCoverArt,
			"track_number": mf.TrackNumber, "disc_number": mf.DiscNumber, "disc_subtitle": mf.DiscSubtitle,
			"year": mf.Year, "date": mf.Date, "original_year": mf.OriginalYear, "original_date": mf.OriginalDate,
			"release_year": mf.ReleaseYear, "release_date": mf.ReleaseDate, "suffix": mf.Suffix,
			"duration": mf.Duration, "bit_rate": mf.BitRate, "sample_rate": mf.SampleRate, "bit_depth": mf.BitDepth,
			"channels": mf.Channels, "codec": mf.Codec, "genre": genre, "sort_title": mf.SortTitle,
			"sort_album_name": mf.SortAlbumName, "sort_artist_name": mf.SortArtistName,
			"sort_album_artist_name": mf.SortAlbumArtistName, "order_title": mf.OrderTitle,
			"order_album_name": mf.OrderAlbumName, "order_artist_name": mf.OrderArtistName,
			"order_album_artist_name": mf.OrderAlbumArtistName, "compilation": mf.Compilation,
			"comment": mf.Comment, "lyrics": mf.Lyrics, "bpm": mf.BPM, "explicit_status": mf.ExplicitStatus,
			"catalog_num": mf.CatalogNum, "mbz_recording_id": mf.MbzRecordingID,
			"mbz_release_track_id": mf.MbzReleaseTrackID, "mbz_album_id": mf.MbzAlbumID,
			"mbz_release_group_id": mf.MbzReleaseGroupID, "mbz_artist_id": mf.MbzArtistID,
			"mbz_album_artist_id": mf.MbzAlbumArtistID, "mbz_album_type": mf.MbzAlbumType,
			"mbz_album_comment": mf.MbzAlbumComment, "rg_album_gain": mf.RGAlbumGain,
			"rg_album_peak": mf.RGAlbumPeak, "rg_track_gain": mf.RGTrackGain, "rg_track_peak": mf.RGTrackPeak,
			"tags": octoTags(mf.Tags), "track_pid": mf.PID, "album_id": mf.AlbumID, "genres": genres,
			"credits": octoCredits(mf.Participants),
		}
		mf.Size = st.Size()
		mfs = append(mfs, mf)
	}
	a := slices.Clone(mfs).ToAlbum()
	genre, genres := octoGenres(a.Tags)
	var embed any
	if a.EmbedArtPath != "" {
		embed = a.EmbedArtPath
	}
	album := map[string]any{
		"name": a.Name, "embed_art_path": embed, "album_artist_id": a.AlbumArtistID, "album_artist": a.AlbumArtist,
		"max_year": a.MaxYear, "min_year": a.MinYear, "date": a.Date, "max_original_year": a.MaxOriginalYear,
		"min_original_year": a.MinOriginalYear, "original_date": a.OriginalDate, "release_date": a.ReleaseDate,
		"compilation": a.Compilation, "comment": a.Comment, "song_count": a.SongCount, "duration": a.Duration,
		"size": a.Size, "discs": a.Discs, "sort_album_name": a.SortAlbumName,
		"sort_album_artist_name": a.SortAlbumArtistName, "order_album_name": a.OrderAlbumName,
		"order_album_artist_name": a.OrderAlbumArtistName, "catalog_num": a.CatalogNum,
		"mbz_album_id": a.MbzAlbumID, "mbz_album_artist_id": a.MbzAlbumArtistID, "mbz_album_type": a.MbzAlbumType,
		"mbz_album_comment": a.MbzAlbumComment, "mbz_release_group_id": a.MbzReleaseGroupID,
		"folder_ids": a.FolderIDs, "explicit_status": a.ExplicitStatus, "rg_album_gain": a.RGAlbumGain,
		"rg_album_peak": a.RGAlbumPeak, "genre": genre, "tags": octoTags(a.Tags),
		"credits": octoCredits(a.Participants), "genres": genres,
	}
	b, _ := json.MarshalIndent(map[string]any{"songs": songs, "go_layer": layers, "album": album}, "", " ")
	if err := os.WriteFile(os.Getenv("OCTO_ORACLE_OUT"), b, 0o644); err != nil {
		t.Fatal(err)
	}
}
